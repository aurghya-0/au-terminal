//! Read-only view of the terminal: scrollback offset, visible cells, cursor
//! visibility, selection highlights and hyperlinks.
//!
//! A viewport maps its visible row 0 to history row
//! `scrollback.len() - scroll_offset`: when scrolled back, the top rows show
//! the tail of the scrollback and the remaining rows show the top of the
//! live screen. The renderer only reads viewports.

use crate::cell::{Attrs, Cell, Color, Hyperlink};
use crate::screen::{Cursor, Damage};
use crate::selection::{Position, Range, SelectionKind, word_bounds};
use crate::terminal::Terminal;

/// A blank cell returned for out-of-range viewport coordinates.
const BLANK_CELL: Cell = Cell {
    ch: ' ',
    fg: Color::Default,
    bg: Color::Default,
    attrs: Attrs {
        bold: false,
        dim: false,
        italic: false,
        underline: crate::cell::Underline::None,
        reverse: false,
        strikethrough: false,
    },
    wide_tail: false,
    extra: None,
    width: 1,
    link: None,
};

/// A read-only snapshot of the visible terminal rows.
pub struct Viewport<'a> {
    terminal: &'a Terminal,
}

impl<'a> Viewport<'a> {
    pub(crate) fn new(terminal: &'a Terminal) -> Self {
        Self { terminal }
    }

    /// Number of columns.
    pub fn cols(&self) -> u16 {
        self.terminal.screen().cols()
    }

    /// Number of visible rows.
    pub fn rows(&self) -> u16 {
        self.terminal.screen().rows()
    }

    /// Lines scrolled back from the live bottom (0 = live screen).
    pub fn scroll_offset(&self) -> usize {
        self.terminal.scroll_offset()
    }

    /// The cell at visible `row`/`col`; out-of-range cells read as blank.
    pub fn cell(&self, row: u16, col: u16) -> &Cell {
        if col >= self.cols() {
            return &BLANK_CELL;
        }
        let Some(history) = self.history_row(row) else {
            return &BLANK_CELL;
        };
        self.cells_and_wrapped(history)
            .and_then(|(cells, _)| cells.get(usize::from(col)))
            .unwrap_or(&BLANK_CELL)
    }

    /// The cursor in visible coordinates, or `None` while scrolled back (the
    /// live cursor is off screen).
    pub fn cursor(&self) -> Option<Cursor> {
        (self.scroll_offset() == 0).then(|| self.terminal.screen().cursor())
    }

    /// The hyperlink at visible `row`/`col`, if that cell is linked.
    pub fn hyperlink(&self, row: u16, col: u16) -> Option<&Hyperlink> {
        self.cell(row, col).hyperlink()
    }

    /// Damage since the last presented frame (delegated to the active screen;
    /// viewport changes mark the active screen fully damaged).
    pub fn damage(&self) -> Damage<'_> {
        self.terminal.screen().damage()
    }

    /// Inclusive selected column range on visible `row`, if any cells there
    /// are selected.
    pub fn selection_span(&self, row: u16) -> Option<(u16, u16)> {
        let range = self.resolve_selection()?;
        let history = self.history_row(row)?;
        if history < range.start.row || history > range.end.row {
            return None;
        }
        let last_col = self.cols().saturating_sub(1);
        let start = if history == range.start.row {
            range.start.col.min(last_col)
        } else {
            0
        };
        let end = if history == range.end.row {
            range.end.col.min(last_col)
        } else {
            last_col
        };
        Some((start.min(end), start.max(end)))
    }

    /// History row index for a visible row.
    pub(crate) fn history_row(&self, row: u16) -> Option<usize> {
        if row >= self.rows() {
            return None;
        }
        let scrollback = self.terminal.scrollback().len();
        let offset = self.terminal.scroll_offset().min(scrollback);
        Some(scrollback - offset + usize::from(row))
    }

    /// Cells and soft-wrap flag of one history row (scrollback or screen).
    pub(crate) fn cells_and_wrapped(&self, history: usize) -> Option<(&'a [Cell], bool)> {
        let scrollback = self.terminal.scrollback();
        if history < scrollback.len() {
            let line = scrollback.line(history)?;
            Some((line.cells.as_slice(), line.wrapped))
        } else {
            let row = u16::try_from(history - scrollback.len()).ok()?;
            let screen = self.terminal.screen();
            if row >= screen.rows() {
                return None;
            }
            Some((screen.row_cells(row), screen.row_wrapped(row)))
        }
    }

    /// Maps a visible cell to selection history coordinates (clamps the
    /// column into the row).
    pub(crate) fn history_position(&self, row: u16, col: u16) -> Option<Position> {
        let history = self.history_row(row)?;
        let max_col = self.cols().saturating_sub(1);
        Some(Position {
            row: history,
            col: col.min(max_col),
        })
    }

    /// Resolves the active selection to inclusive history coordinates,
    /// expanding words/lines and whole wide glyphs.
    pub(crate) fn resolve_selection(&self) -> Option<Range> {
        let selection = self.terminal.selection()?;
        let last_col = self.cols().saturating_sub(1);
        let origin = Position {
            row: selection.origin().row,
            col: selection.origin().col.min(last_col),
        };
        let head = Position {
            row: selection.head().row,
            col: selection.head().col.min(last_col),
        };
        let (mut start, mut end) = match selection.kind() {
            SelectionKind::Linear => {
                if origin <= head {
                    (origin, head)
                } else {
                    (head, origin)
                }
            }
            SelectionKind::Word => {
                let origin_word = self.word_at(origin);
                let head_word = self.word_at(head);
                if origin <= head {
                    (
                        Position {
                            row: origin.row,
                            col: origin_word.0,
                        },
                        Position {
                            row: head.row,
                            col: head_word.1,
                        },
                    )
                } else {
                    (
                        Position {
                            row: head.row,
                            col: head_word.0,
                        },
                        Position {
                            row: origin.row,
                            col: origin_word.1,
                        },
                    )
                }
            }
            SelectionKind::Line => {
                let (first, last) = if origin.row <= head.row {
                    (origin.row, head.row)
                } else {
                    (head.row, origin.row)
                };
                (
                    Position { row: first, col: 0 },
                    Position {
                        row: last,
                        col: last_col,
                    },
                )
            }
        };

        // Never select half of a wide glyph: widen the range to the pair.
        if let Some((cells, _)) = self.cells_and_wrapped(start.row)
            && let Some(cell) = cells.get(usize::from(start.col))
            && cell.wide_tail
            && start.col > 0
        {
            start.col -= 1;
        }
        if let Some((cells, _)) = self.cells_and_wrapped(end.row)
            && let Some(cell) = cells.get(usize::from(end.col))
            && !cell.wide_tail
            && cell.width == 2
            && end.col < last_col
        {
            end.col += 1;
        }
        Some(Range { start, end })
    }

    /// Word bounds on the history row containing `position`.
    fn word_at(&self, position: Position) -> (u16, u16) {
        self.cells_and_wrapped(position.row)
            .map_or((position.col, position.col), |(cells, _)| {
                word_bounds(cells, position.col)
            })
    }

    /// Copies the selected text: trailing spaces trimmed per line, soft
    /// wrapped rows joined without a newline.
    pub(crate) fn selection_text(&self) -> Option<String> {
        let range = self.resolve_selection()?;
        let mut out = String::new();
        for history in range.start.row..=range.end.row {
            let Some((cells, wrapped)) = self.cells_and_wrapped(history) else {
                break;
            };
            if cells.is_empty() {
                if history < range.end.row && !wrapped {
                    out.push('\n');
                }
                continue;
            }
            let last = cells.len() - 1;
            let start = if history == range.start.row {
                usize::from(range.start.col)
            } else {
                0
            };
            let end = if history == range.end.row {
                usize::from(range.end.col)
            } else {
                last
            }
            .min(last);
            let line_start = out.len();
            for cell in cells.iter().take(end + 1).skip(start) {
                if cell.wide_tail {
                    continue;
                }
                out.push(cell.ch);
                if let Some(extra) = &cell.extra {
                    out.push_str(extra);
                }
            }
            while out.len() > line_start && out.ends_with(' ') {
                out.pop();
            }
            if history < range.end.row && !wrapped {
                out.push('\n');
            }
        }
        Some(out)
    }
}
