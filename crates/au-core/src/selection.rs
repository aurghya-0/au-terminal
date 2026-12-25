//! Text selection state and word-boundary detection.

use crate::cell::Cell;

/// How a selection expands between its anchor and focus cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    /// Character cells from the anchor to the focus (drag selection).
    Linear,
    /// Whole words containing the anchor and focus (double click).
    Word,
    /// Whole screen lines from the anchor row to the focus row (triple click).
    Line,
}

/// A cell position in terminal-history coordinates: `row` counts from the
/// oldest scrollback line (0) through the scrollback into the live screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    /// History row index.
    pub row: usize,
    /// Column within the row.
    pub col: u16,
}

/// Active selection: the click origin and the current drag head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    origin: Position,
    head: Position,
    kind: SelectionKind,
}

impl Selection {
    /// Creates a selection from an origin and head position.
    pub fn new(origin: Position, head: Position, kind: SelectionKind) -> Self {
        Self { origin, head, kind }
    }

    /// Selection granularity.
    pub fn kind(&self) -> SelectionKind {
        self.kind
    }

    /// Where the selection started (the click).
    pub fn origin(&self) -> Position {
        self.origin
    }

    /// The current drag end.
    pub fn head(&self) -> Position {
        self.head
    }

    /// Whether origin and head are the same cell (a plain click with no drag).
    pub fn is_collapsed(&self) -> bool {
        self.origin == self.head
    }

    pub(crate) fn set_head(&mut self, head: Position) -> bool {
        if self.head == head {
            return false;
        }
        self.head = head;
        true
    }

    /// Adjusts positions after `evicted` old lines left the scrollback.
    /// Returns `false` when the selection referred to evicted content and
    /// must be cleared.
    pub(crate) fn on_evict(&mut self, evicted: usize) -> bool {
        if self.origin.row < evicted || self.head.row < evicted {
            return false;
        }
        self.origin.row -= evicted;
        self.head.row -= evicted;
        true
    }
}

/// Inclusive resolved range of a selection in history coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub start: Position,
    pub end: Position,
}

/// Finds the inclusive column range of the whitespace-delimited word at
/// `col` in `cells`. Returns a single-column range when the cell is blank.
pub(crate) fn word_bounds(cells: &[Cell], col: u16) -> (u16, u16) {
    if cells.is_empty() {
        return (0, 0);
    }
    let max_col = cells.len() - 1;
    let mut col = usize::from(col).min(max_col);
    if cells[col].wide_tail && col > 0 {
        col -= 1;
    }
    let col_u16 = u16::try_from(col).unwrap_or(u16::MAX);
    if !is_word_cell(&cells[col]) {
        return (col_u16, col_u16);
    }

    let mut start = col;
    while start > 0 {
        let candidate = if cells[start - 1].wide_tail {
            start.saturating_sub(2)
        } else {
            start - 1
        };
        if is_word_cell(&cells[candidate]) {
            start = candidate;
        } else {
            break;
        }
    }

    let width = usize::from(cells[col].width.max(1)).max(1);
    let mut last = (col + width - 1).min(max_col);
    let mut next = col + width;
    while next <= max_col {
        if cells[next].wide_tail {
            next += 1;
            continue;
        }
        if !is_word_cell(&cells[next]) {
            break;
        }
        let width = usize::from(cells[next].width.max(1)).max(1);
        last = (next + width - 1).min(max_col);
        next += width;
    }
    (
        u16::try_from(start).unwrap_or(u16::MAX),
        u16::try_from(last).unwrap_or(u16::MAX),
    )
}

/// Whether the cell belongs to a selectable word (non-whitespace).
fn is_word_cell(cell: &Cell) -> bool {
    if cell.wide_tail {
        return false;
    }
    if cell.ch.is_whitespace() {
        return cell
            .extra
            .as_deref()
            .is_some_and(|extra| extra.chars().any(|ch| !ch.is_whitespace()));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{Position, Selection, SelectionKind, word_bounds};
    use crate::cell::Cell;

    fn row(text: &str) -> Vec<Cell> {
        text.chars()
            .map(|ch| Cell {
                ch,
                ..Cell::default()
            })
            .collect()
    }

    #[test]
    fn word_bounds_select_whole_words_and_urls() {
        let cells = row("see https://x.y/z now");
        let (start, end) = word_bounds(&cells, 10);
        let word: String = (start..=end)
            .map(|col| cells[usize::from(col)].ch)
            .collect();
        assert_eq!(word, "https://x.y/z");
        // Clicking whitespace yields that single column.
        assert_eq!(word_bounds(&cells, 3), (3, 3));
        // The last word is bounded by the end of the row.
        assert_eq!(word_bounds(&cells, 20), (18, 20));
    }

    #[test]
    fn word_bounds_keep_wide_cells_whole() {
        let mut cells = row("a宽b");
        cells[1].width = 2;
        cells.insert(
            2,
            Cell {
                wide_tail: true,
                ..Cell::default()
            },
        );
        // Clicking the wide tail expands to the lead and the whole run.
        assert_eq!(word_bounds(&cells, 2), (0, 3));
    }

    #[test]
    fn selection_eviction_shifts_or_clears() {
        let origin = Position { row: 2, col: 0 };
        let head = Position { row: 4, col: 3 };
        let mut selection = Selection::new(origin, head, SelectionKind::Linear);
        assert!(selection.on_evict(2));
        assert_eq!(
            selection.origin(),
            Position { row: 0, col: 0 },
            "positions shift up"
        );
        assert_eq!(selection.head(), Position { row: 2, col: 3 });
        assert!(!selection.on_evict(1), "evicted start clears selection");
    }
}
