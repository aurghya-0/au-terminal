//! One screen: the cell grid, cursor, scroll margins, modes and SGR pen.

use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;

use crate::cell::{Attrs, Cell, Color, Pen};
use crate::row::Row;

/// Cursor position, 0-based, in cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
}

/// Which rows of a screen changed since damage was last cleared.
///
/// Renderers read this from [`Screen::damage`] to rebuild only the rows that
/// changed. A full damage flag means everything must be redrawn (the layout
/// changed, the screen was cleared or scrolled, or the active screen was
/// switched); in that case every row is reported by [`Self::changed_rows`].
#[derive(Clone, Copy, Debug)]
pub struct Damage<'a> {
    full: bool,
    rows: &'a [bool],
}

impl Damage<'_> {
    /// Whether the whole screen must be redrawn.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Whether no row changed.
    pub fn is_empty(&self) -> bool {
        !self.full && !self.rows.iter().any(|&dirty| dirty)
    }

    /// Whether `row` changed and must be redrawn.
    pub fn includes(&self, row: u16) -> bool {
        self.full || self.rows.get(usize::from(row)).copied().unwrap_or(false)
    }

    /// The rows that changed, in ascending order.
    pub fn changed_rows(&self) -> impl Iterator<Item = u16> + '_ {
        self.rows
            .iter()
            .enumerate()
            .filter(|entry| *entry.1)
            .map(|(row, _)| u16::try_from(row).unwrap_or(u16::MAX))
    }
}

/// Which mouse reporting protocol is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseMode {
    /// No mouse reporting.
    #[default]
    Off,
    /// Press only (`1000`).
    Press,
    /// Press and drag (`1002`).
    Drag,
    /// Every motion event (`1003`).
    Motion,
}

/// Terminal modes toggled by `DECSET`/`DECRST` and friends.
// Each mode is an independent flag; a bitset would obscure the meaning.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Modes {
    /// Autowrap at the right margin (`DECAWM`, on by default).
    pub autowrap: bool,
    /// Insert mode (`IRM`, ANSI mode 4): printing shifts the rest of the line right.
    pub insert_mode: bool,
    /// Linefeed mode (`LNM`, ANSI mode 20): LF/VT/FF also carriage-return.
    pub linefeed_mode: bool,
    /// Origin mode: cursor addressing is relative to the scroll region.
    pub origin: bool,
    /// Whether the cursor is shown.
    pub cursor_visible: bool,
    /// Whether the cursor blinks.
    pub cursor_blink: bool,
    /// Application cursor keys (`DECCKM`), affects key encoding later.
    pub app_cursor: bool,
    /// Bracketed paste mode (`2004`).
    pub bracketed_paste: bool,
    /// Focus event reporting (`1004`).
    pub focus_events: bool,
    /// Mouse reporting protocol.
    pub mouse: MouseMode,
    /// SGR mouse encoding (`1006`).
    pub mouse_sgr: bool,
}

impl Default for Modes {
    fn default() -> Self {
        Self {
            autowrap: true,
            insert_mode: false,
            linefeed_mode: false,
            origin: false,
            cursor_visible: true,
            cursor_blink: true,
            app_cursor: false,
            bracketed_paste: false,
            focus_events: false,
            mouse: MouseMode::Off,
            mouse_sgr: false,
        }
    }
}

/// Cursor state saved by `DECSC` and restored by `DECRC`.
#[derive(Clone, Debug, Default)]
struct SavedCursor {
    row: u16,
    col: u16,
    pen: Pen,
    wrap_pending: bool,
    origin: bool,
}

/// Character set designated into a G slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Charset {
    /// Plain US-ASCII.
    #[default]
    Ascii,
    /// DEC Special Graphics (line drawing).
    SpecialGraphics,
}

/// A full terminal screen.
#[derive(Debug)]
pub struct Screen {
    cols: u16,
    rows: u16,
    cells: Vec<Cell>,
    cursor: Cursor,
    pen: Pen,
    saved: SavedCursor,
    scroll_top: u16,
    scroll_bottom: u16,
    modes: Modes,
    /// The last written cell is at the margin; the next printable character
    /// wraps first. This is how xterm delays the wrap.
    wrap_pending: bool,
    /// One entry per row: whether the next row continues it (soft wrap).
    wrapped: Vec<bool>,
    /// One entry per column: whether a tab stop is set there.
    tabs: Vec<bool>,
    /// Whether G0/G1 are line-drawing or ASCII, and which one is active.
    g0: Charset,
    g1: Charset,
    gl: u8,
    /// Whether the whole screen is damaged; `damage_rows` is all true then.
    damage_full: bool,
    /// Per-row damage flags since the renderer last cleared them.
    damage_rows: Vec<bool>,
}

impl Screen {
    /// Creates an empty screen of `cols`x`rows` (both clamped to at least 1).
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            cells: vec![Cell::default(); usize::from(cols) * usize::from(rows)],
            cursor: Cursor::default(),
            pen: Pen::default(),
            saved: SavedCursor::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            modes: Modes::default(),
            wrap_pending: false,
            wrapped: vec![false; usize::from(rows)],
            tabs: default_tabs(cols),
            g0: Charset::Ascii,
            g1: Charset::Ascii,
            gl: 0,
            damage_full: true,
            damage_rows: vec![true; usize::from(rows)],
        }
    }

    /// Which rows changed since the last [`Self::clear_damage`].
    pub fn damage(&self) -> Damage<'_> {
        Damage {
            full: self.damage_full,
            rows: &self.damage_rows,
        }
    }

    /// Clears accumulated damage once the screen has been drawn.
    pub fn clear_damage(&mut self) {
        self.damage_full = false;
        self.damage_rows.fill(false);
    }

    /// Marks the whole screen as damaged.
    pub(crate) fn mark_damaged(&mut self) {
        self.damage_full = true;
        self.damage_rows.fill(true);
    }

    /// Marks the cursor's row as damaged (e.g. when cursor visibility
    /// changes without the grid changing).
    pub(crate) fn touch_cursor(&mut self) {
        let row = self.cursor.row;
        self.touch(row);
    }

    /// Marks one row as changed.
    fn touch(&mut self, row: u16) {
        if let Some(dirty) = self.damage_rows.get_mut(usize::from(row)) {
            *dirty = true;
        }
    }

    /// Marks the cursor rows before and after a cursor movement.
    fn touch_cursor_move(&mut self, old_row: u16) {
        self.touch(old_row);
        let row = self.cursor.row;
        self.touch(row);
    }

    /// Number of columns.
    pub fn cols(&self) -> u16 {
        self.cols
    }

    /// Number of rows.
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// The cell at `row`/`col` (0-based).
    ///
    /// # Panics
    /// Panics if the coordinates are outside the screen.
    pub fn cell(&self, row: u16, col: u16) -> &Cell {
        &self.cells[self.index(row, col)]
    }

    /// The cells of one row (used by viewports and selection).
    pub(crate) fn row_cells(&self, row: u16) -> &[Cell] {
        let range = self.row_range(row);
        &self.cells[range]
    }

    /// Whether one row is soft-wrapped into the next.
    pub(crate) fn row_wrapped(&self, row: u16) -> bool {
        self.wrapped[usize::from(row)]
    }

    /// Current cursor position.
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    /// Whether the next printable character wraps to the next row first.
    pub(crate) fn wrap_pending(&self) -> bool {
        self.wrap_pending
    }

    /// Active modes.
    pub fn modes(&self) -> &Modes {
        &self.modes
    }

    /// Mutable access for the parser glue in `Terminal`.
    pub(crate) fn modes_mut(&mut self) -> &mut Modes {
        &mut self.modes
    }

    /// Current pen (SGR state).
    pub fn pen(&self) -> &Pen {
        &self.pen
    }

    pub(crate) fn pen_mut(&mut self) -> &mut Pen {
        &mut self.pen
    }

    /// Scroll region as inclusive 0-based rows.
    pub fn scroll_region(&self) -> (u16, u16) {
        (self.scroll_top, self.scroll_bottom)
    }

    /// Resizes the grid without reflow: content is anchored top-left, the
    /// cursor is clamped and margins reset. Reflow is a separate M2 step.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        let mut cells = vec![Cell::default(); usize::from(cols) * usize::from(rows)];
        for row in 0..rows.min(self.rows) {
            for col in 0..cols.min(self.cols) {
                cells[usize::from(row) * usize::from(cols) + usize::from(col)] =
                    self.cells[self.index(row, col)].clone();
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.cells = cells;
        self.cursor.row = self.cursor.row.min(rows - 1);
        self.cursor.col = self.cursor.col.min(cols - 1);
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.wrap_pending = false;
        self.wrapped = vec![false; usize::from(rows)];
        self.resize_tabs(cols);
        // Truncation can split a wide character at the right edge.
        for row in 0..rows {
            self.sanitize_row(row);
        }
        self.damage_rows = vec![true; usize::from(rows)];
        self.damage_full = true;
    }

    /// Fills the whole screen with blanks and homes the cursor.
    pub(crate) fn clear(&mut self) {
        self.cells.fill(Cell::default());
        self.cursor = Cursor::default();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.wrap_pending = false;
        self.wrapped.fill(false);
        self.mark_damaged();
    }

    /// Snapshot of the screen rows, oldest first (used by reflow).
    pub(crate) fn to_rows(&self) -> Vec<Row> {
        (0..self.rows)
            .map(|row| Row {
                cells: self.cells[self.row_range(row)].to_vec(),
                wrapped: self.wrapped[usize::from(row)],
            })
            .collect()
    }

    /// Replaces the whole content after a reflow. `content` must have
    /// exactly `rows` entries of `cols` cells each; margins reset and the
    /// cursor's pending-wrap state is restored from `wrap_pending`.
    pub(crate) fn set_content(
        &mut self,
        cols: u16,
        rows: u16,
        content: Vec<Row>,
        cursor_row: u16,
        cursor_col: u16,
        wrap_pending: bool,
    ) {
        self.cols = cols;
        self.rows = rows;
        self.cells.clear();
        self.wrapped.clear();
        for row in content {
            self.cells.extend(row.cells);
            self.wrapped.push(row.wrapped);
        }
        self.cursor = Cursor {
            row: cursor_row.min(rows - 1),
            col: cursor_col.min(cols - 1),
        };
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.wrap_pending = wrap_pending;
        self.resize_tabs(cols);
        self.damage_rows = vec![true; usize::from(rows)];
        self.damage_full = true;
    }

    /// Keeps existing tab stops and adds defaults for new columns.
    fn resize_tabs(&mut self, cols: u16) {
        let old = self.tabs.len();
        self.tabs.resize(usize::from(cols), false);
        for (col, stop) in self.tabs.iter_mut().enumerate().skip(old) {
            *stop = col % 8 == 0;
        }
    }

    /// Fills the whole screen with `ch` and homes the cursor (`DECALN`).
    pub(crate) fn fill_with(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        let text = ch.encode_utf8(&mut buf);
        self.cells.fill(Cell {
            ch,
            width: crate::cell::cluster_width(text),
            ..Cell::default()
        });
        self.cursor = Cursor::default();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.wrap_pending = false;
        self.mark_damaged();
    }

    fn index(&self, row: u16, col: u16) -> usize {
        usize::from(row) * usize::from(self.cols) + usize::from(col)
    }

    fn row_range(&self, row: u16) -> std::ops::Range<usize> {
        let start = self.index(row, 0);
        start..start + usize::from(self.cols)
    }

    fn clear_row(&mut self, row: u16) {
        let range = self.row_range(row);
        self.fill_blank(range);
    }

    /// Clears the whole glyph covering `col`: for half of a wide character
    /// both halves are removed so no orphan survives.
    fn clear_glyph_at(&mut self, row: u16, col: u16) {
        self.touch(row);
        let index = self.index(row, col);
        if self.cells[index].wide_tail {
            if col > 0 {
                self.cells[index - 1] = Cell::default();
            }
            self.cells[index] = Cell::default();
        } else if self.cells[index].width == 2 {
            self.cells[index] = Cell::default();
            if col + 1 < self.cols {
                self.cells[index + 1] = Cell::default();
            }
        }
    }

    /// Repairs wide-character pairs on `row` after an operation that may
    /// have split one (erasing, inserting, deleting, resizing).
    fn sanitize_row(&mut self, row: u16) {
        let cols = usize::from(self.cols);
        let start = self.index(row, 0);
        let cells = &mut self.cells[start..start + cols];
        for col in 0..cols {
            if cells[col].wide_tail && !(col > 0 && is_wide_lead(&cells[col - 1])) {
                cells[col] = Cell::default();
            }
        }
        for col in 0..cols {
            let has_tail = col + 1 < cols && cells[col + 1].wide_tail;
            if is_wide_lead(&cells[col]) && !has_tail {
                cells[col] = Cell::default();
            }
        }
    }

    // ---- cursor movement -------------------------------------------------

    pub(crate) fn carriage_return(&mut self) {
        let old_row = self.cursor.row;
        self.cursor.col = 0;
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn backspace(&mut self) {
        let old_row = self.cursor.row;
        self.cursor.col = self.cursor.col.saturating_sub(1);
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn tab(&mut self) {
        let old_row = self.cursor.row;
        let start = usize::from(self.cursor.col) + 1;
        let next = (start..self.tabs.len())
            .find(|&col| self.tabs[col])
            .map_or(self.cols - 1, |col| u16::try_from(col).unwrap_or(u16::MAX));
        self.cursor.col = next;
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn back_tab(&mut self) {
        let old_row = self.cursor.row;
        let start = usize::from(self.cursor.col);
        let prev = (0..start)
            .rfind(|&col| self.tabs[col])
            .map_or(0, |col| u16::try_from(col).unwrap_or(0));
        self.cursor.col = prev;
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    /// Sets a tab stop at the cursor (`HTS`).
    pub(crate) fn set_tab_stop(&mut self) {
        let col = usize::from(self.cursor.col);
        if let Some(stop) = self.tabs.get_mut(col) {
            *stop = true;
        }
    }

    /// Clears the tab stop at the cursor (`TBC 0`).
    pub(crate) fn clear_tab_stop(&mut self) {
        let col = usize::from(self.cursor.col);
        if let Some(stop) = self.tabs.get_mut(col) {
            *stop = false;
        }
    }

    /// Clears every tab stop (`TBC 3`).
    pub(crate) fn clear_all_tab_stops(&mut self) {
        self.tabs.fill(false);
    }

    pub(crate) fn move_up(&mut self, n: u16) {
        let old_row = self.cursor.row;
        let limit = if self.cursor.row >= self.scroll_top {
            self.scroll_top
        } else {
            0
        };
        self.cursor.row = self.cursor.row.saturating_sub(n.max(1)).max(limit);
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn move_down(&mut self, n: u16) {
        let old_row = self.cursor.row;
        let limit = if self.cursor.row <= self.scroll_bottom {
            self.scroll_bottom
        } else {
            self.rows - 1
        };
        self.cursor.row = self.cursor.row.saturating_add(n.max(1)).min(limit);
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn move_left(&mut self, n: u16) {
        let old_row = self.cursor.row;
        self.cursor.col = self.cursor.col.saturating_sub(n.max(1));
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn move_right(&mut self, n: u16) {
        let old_row = self.cursor.row;
        self.cursor.col = self.cursor.col.saturating_add(n.max(1)).min(self.cols - 1);
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn goto(&mut self, row: u16, col: u16) {
        let old_row = self.cursor.row;
        self.cursor.row = row.min(self.rows - 1);
        self.cursor.col = col.min(self.cols - 1);
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    pub(crate) fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        if top >= bottom || bottom >= self.rows {
            return;
        }
        let old_row = self.cursor.row;
        self.scroll_top = top;
        self.scroll_bottom = bottom;
        self.cursor.row = if self.modes.origin { top } else { 0 };
        self.cursor.col = 0;
        self.wrap_pending = false;
        self.touch_cursor_move(old_row);
    }

    /// Copies the cursor position from another screen (used when switching
    /// between the main and alternate screens).
    pub(crate) fn copy_cursor_from(&mut self, other: &Self) {
        self.cursor = other.cursor;
    }

    /// Soft terminal reset (`DECSTR`): defaults modes, pen, margins and the
    /// saved cursor, while leaving the screen contents and cursor in place.
    pub(crate) fn soft_reset(&mut self) {
        self.modes = Modes::default();
        self.pen = Pen::default();
        self.saved = SavedCursor::default();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.wrap_pending = false;
    }

    pub(crate) fn save_cursor(&mut self) {
        self.saved = SavedCursor {
            row: self.cursor.row,
            col: self.cursor.col,
            pen: self.pen.clone(),
            wrap_pending: self.wrap_pending,
            origin: self.modes.origin,
        };
    }

    pub(crate) fn restore_cursor(&mut self) {
        let old_row = self.cursor.row;
        self.cursor.row = self.saved.row.min(self.rows - 1);
        self.cursor.col = self.saved.col.min(self.cols - 1);
        self.pen = self.saved.pen.clone();
        self.wrap_pending = self.saved.wrap_pending;
        self.modes.origin = self.saved.origin;
        self.touch_cursor_move(old_row);
    }

    // ---- charsets --------------------------------------------------------

    /// Designates a charset into G0 or G1 (`ESC ( x` / `ESC ) x`).
    pub(crate) fn designate_charset(&mut self, slot: u8, designator: u8) {
        let charset = match designator {
            b'0' => Charset::SpecialGraphics,
            _ => Charset::Ascii,
        };
        match slot {
            0 => self.g0 = charset,
            1 => self.g1 = charset,
            _ => {}
        }
    }

    /// Selects G0 or G1 as the active charset (`SI`/`SO`).
    pub(crate) fn shift_charset(&mut self, gl: u8) {
        self.gl = gl;
    }

    /// Maps a character through the active charset.
    pub(crate) fn translate(&self, ch: char) -> char {
        let active = if self.gl == 1 { self.g1 } else { self.g0 };
        match active {
            Charset::Ascii => ch,
            Charset::SpecialGraphics => special_graphics(ch),
        }
    }

    // ---- background color erase ------------------------------------------

    /// A blank cell styled with the current background (BCE).
    fn blank(&self) -> Cell {
        Cell {
            bg: self.pen.bg,
            ..Cell::default()
        }
    }

    /// Fills `range` with background-erased blanks.
    fn fill_blank(&mut self, range: std::ops::Range<usize>) {
        let blank = self.blank();
        self.cells[range].fill(blank);
    }

    // ---- writing ---------------------------------------------------------

    /// Writes one grapheme cluster at the cursor.
    ///
    /// Returns the row that scrolled off the top, if any, so the caller can
    /// move it to scrollback.
    pub(crate) fn put_cluster(&mut self, text: &str, autowrap: bool) -> Option<Row> {
        if text.is_empty() {
            return None;
        }
        let mut width = usize::from(crate::cell::cluster_width(text));
        if width == 0 {
            // A combining-only cluster belongs to the previous cell; if it
            // joins the previous grapheme (and possibly widens it, e.g. a
            // variation selector), fold it in properly.
            if !self.try_extend_previous(text) {
                self.extend_previous(text);
            }
            return None;
        }
        // A cluster that continues the previous cell (e.g. a ZWJ emoji
        // split across pty chunks) extends it instead of taking a new cell.
        if self.try_extend_previous(text) {
            return None;
        }

        let mut scrolled = None;
        if self.wrap_pending && autowrap {
            self.mark_wrapped();
            self.carriage_return();
            scrolled = self.line_feed();
        }
        self.wrap_pending = false;

        let mut text = text;
        if width == 2 && self.cursor.col + 1 >= self.cols {
            // A wide character cannot straddle the margin: blank the last
            // cell and continue on the next line.
            let row = self.cursor.row;
            let col = self.cursor.col;
            self.clear_glyph_at(row, col);
            if autowrap {
                self.mark_wrapped();
                self.carriage_return();
                scrolled = self.line_feed();
            }
            if self.cursor.col + 1 >= self.cols {
                // Still no room (autowrap is off or there is one column):
                // degrade to a blank rather than leave half a glyph.
                text = " ";
                width = 1;
            }
        }

        if self.modes.insert_mode {
            self.insert_chars(u16::try_from(width).unwrap_or(1));
        }
        let row = self.cursor.row;
        let col = self.cursor.col;
        // Overwriting half of a wide glyph must remove the other half too.
        self.clear_glyph_at(row, col);
        if width == 2 {
            self.clear_glyph_at(row, col + 1);
        }
        let index = self.index(row, col);
        self.cells[index] = Cell::with_pen(text, &self.pen);
        if width == 2 && col + 1 < self.cols {
            let tail = self.index(row, col + 1);
            self.cells[tail] = Cell {
                wide_tail: true,
                ..Cell::with_pen(" ", &self.pen)
            };
        }

        let next = col + u16::try_from(width).unwrap_or(1);
        if next >= self.cols {
            self.cursor.col = self.cols - 1;
            self.wrap_pending = true;
        } else {
            self.cursor.col = next;
        }
        self.touch(row);
        scrolled
    }

    /// Test helper: writes a single character as its own cluster.
    #[cfg(test)]
    pub(crate) fn put_char(&mut self, ch: char, autowrap: bool) -> Option<Row> {
        let mut buf = [0u8; 4];
        self.put_cluster(ch.encode_utf8(&mut buf), autowrap)
    }

    /// Records that the cursor's row continues on the next row.
    fn mark_wrapped(&mut self) {
        let row = usize::from(self.cursor.row);
        self.wrapped[row] = true;
    }

    /// Cell position just before the cursor, accounting for pending wrap and
    /// skipping back from the tail half of a wide glyph.
    fn previous_cell(&self) -> Option<(u16, u16)> {
        let (row, col) = if self.wrap_pending {
            (self.cursor.row, self.cursor.col)
        } else if self.cursor.col > 0 {
            (self.cursor.row, self.cursor.col - 1)
        } else if self.cursor.row > 0 {
            (self.cursor.row - 1, self.cols - 1)
        } else {
            return None;
        };
        if self.cells[self.index(row, col)].wide_tail && col > 0 {
            Some((row, col - 1))
        } else {
            Some((row, col))
        }
    }

    /// Appends `text` to the previous cell without changing its width.
    fn extend_previous(&mut self, text: &str) -> bool {
        let Some((row, col)) = self.previous_cell() else {
            return false;
        };
        let index = self.index(row, col);
        self.cells[index].push_extra(text);
        self.touch(row);
        true
    }

    /// Extends the previous cell when `text` continues its grapheme cluster
    /// (combining marks, ZWJ sequences, modifiers, regional-indicator pairs
    /// split across input chunks).
    ///
    /// If the combined cluster becomes two columns wide while the cursor is
    /// right after it, the previous cell is widened together with its tail.
    /// Returns `true` when the text was folded into the previous cell.
    fn try_extend_previous(&mut self, text: &str) -> bool {
        let Some((row, col)) = self.previous_cell() else {
            return false;
        };
        let index = self.index(row, col);
        let prev = &self.cells[index];
        let first = text.chars().next().unwrap_or(' ');
        let prev_last = prev
            .extra
            .as_ref()
            .and_then(|extra| extra.chars().next_back())
            .unwrap_or(prev.ch);
        let zero_width = crate::cell::cluster_width(text) == 0;
        let continuation_start =
            first == '\u{200D}' || is_regional_indicator(first) || is_emoji_modifier(first);
        let continuation_context = prev_last == '\u{200D}'
            || (is_regional_indicator(prev_last) && is_regional_indicator(first));
        if !(zero_width || continuation_start || continuation_context) {
            return false;
        }
        let prev_extra_len = prev.extra.as_ref().map_or(0, |extra| extra.len());
        let budget = crate::cell::MAX_EXTRA_BYTES.saturating_sub(prev_extra_len);
        let text = crate::cell::extra_prefix(text, budget);
        if text.is_empty() {
            return true;
        }
        let prev_text = prev.text();
        let mut joined = String::with_capacity(prev_text.len() + text.len());
        joined.push_str(&prev_text);
        joined.push_str(text);
        if joined.graphemes(true).count() != 1 {
            return false;
        }

        let prev_width = self.cells[index].width;
        let new_width = crate::cell::cluster_width(&joined);
        let tail_col = col + 1;
        if prev_width == 1
            && new_width == 2
            && tail_col < self.cols
            && self.cursor.row == row
            && !self.wrap_pending
            && self.cursor.col == tail_col
        {
            // The cursor sat exactly on the cell that must become the tail:
            // clear it and widen the previous cell into a pair.
            self.clear_glyph_at(row, tail_col);
            let (fg, bg, attrs, link) = {
                let lead = &mut self.cells[index];
                let mut chars = joined.chars();
                lead.ch = chars.next().unwrap_or(' ');
                let rest = chars.as_str();
                lead.extra = (!rest.is_empty()).then(|| Box::new(rest.to_string()));
                lead.width = 2;
                (lead.fg, lead.bg, lead.attrs, lead.link.clone())
            };
            let tail = self.index(row, tail_col);
            self.cells[tail] = Cell {
                wide_tail: true,
                ..Cell::with_pen(
                    " ",
                    &Pen {
                        fg,
                        bg,
                        attrs,
                        link,
                    },
                )
            };
            let next = tail_col + 1;
            if next >= self.cols {
                self.cursor.col = self.cols - 1;
                self.wrap_pending = true;
            } else {
                self.cursor.col = next;
            }
            self.touch(row);
            return true;
        }

        // Same width (or no room to widen): keep the grid layout stable and
        // append the rest of the cluster to the previous cell.
        self.cells[index].push_extra(text);
        self.touch(row);
        true
    }

    /// Moves down one line, scrolling at the bottom margin.
    pub(crate) fn line_feed(&mut self) -> Option<Row> {
        let old_row = self.cursor.row;
        self.wrap_pending = false;
        let scrolled = if self.cursor.row == self.scroll_bottom {
            let mut leaving = None;
            self.scroll_up_into(1, |row| leaving = Some(row));
            leaving
        } else {
            if self.cursor.row + 1 < self.rows {
                self.cursor.row += 1;
            }
            None
        };
        self.touch_cursor_move(old_row);
        scrolled
    }

    /// Moves up one line, scrolling down at the top margin.
    pub(crate) fn reverse_index(&mut self) {
        let old_row = self.cursor.row;
        self.wrap_pending = false;
        if self.cursor.row == self.scroll_top {
            self.scroll_down(1);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
        self.touch_cursor_move(old_row);
    }

    // ---- scrolling -------------------------------------------------------

    /// Scrolls the region up by `n` lines. Returns the rows that left the
    /// screen, oldest first, when the region covers the whole screen
    /// (candidates for scrollback).
    pub(crate) fn scroll_up(&mut self, n: u16) -> Vec<Row> {
        let mut leaving = Vec::new();
        self.scroll_up_into(n, |row| leaving.push(row));
        leaving
    }

    /// Scrolls up by `n` lines, handing each leaving row to `emit` without
    /// allocating when the row is not needed.
    fn scroll_up_into(&mut self, n: u16, mut emit: impl FnMut(Row)) {
        let region = self.scroll_bottom - self.scroll_top + 1;
        let n = n.max(1).min(region);
        let cols = usize::from(self.cols);
        let top = usize::from(self.scroll_top);
        let bottom = usize::from(self.scroll_bottom);
        let full = self.scroll_top == 0 && self.scroll_bottom + 1 == self.rows;
        let blank = self.blank();
        for _ in 0..n {
            if full {
                emit(Row {
                    cells: self.cells[top * cols..(top + 1) * cols].to_vec(),
                    wrapped: self.wrapped[top],
                });
            }
            self.cells[top * cols..(bottom + 1) * cols].rotate_left(cols);
            self.wrapped[top..=bottom].rotate_left(1);
            self.cells[bottom * cols..(bottom + 1) * cols].fill(blank.clone());
            self.wrapped[bottom] = false;
        }
        for row in top..=bottom {
            self.touch(u16::try_from(row).unwrap_or(u16::MAX));
        }
    }

    /// Scrolls the region down by `n` lines.
    pub(crate) fn scroll_down(&mut self, n: u16) {
        let region = self.scroll_bottom - self.scroll_top + 1;
        let n = n.max(1).min(region);
        let cols = usize::from(self.cols);
        let top = usize::from(self.scroll_top);
        let bottom = usize::from(self.scroll_bottom);
        let blank = self.blank();
        for _ in 0..n {
            self.cells[top * cols..(bottom + 1) * cols].rotate_right(cols);
            self.wrapped[top..=bottom].rotate_right(1);
            self.cells[top * cols..(top + 1) * cols].fill(blank.clone());
            self.wrapped[top] = false;
        }
        for row in top..=bottom {
            self.touch(u16::try_from(row).unwrap_or(u16::MAX));
        }
    }

    // ---- editing ---------------------------------------------------------

    /// Inserts `n` blank characters at the cursor, shifting the rest right.
    pub(crate) fn insert_chars(&mut self, n: u16) {
        let cols = usize::from(self.cols);
        let col = usize::from(self.cursor.col);
        let n = usize::from(n).max(1).min(cols - col);
        let start = self.index(self.cursor.row, 0);
        let col_start = start + col;
        self.cells[col_start..start + cols].rotate_right(n);
        self.fill_blank(col_start..col_start + n);
        let row = self.cursor.row;
        self.sanitize_row(row);
        self.touch(row);
    }

    /// Deletes `n` characters at the cursor, shifting the rest left.
    pub(crate) fn delete_chars(&mut self, n: u16) {
        let cols = usize::from(self.cols);
        let col = usize::from(self.cursor.col);
        let n = usize::from(n).max(1).min(cols - col);
        let start = self.index(self.cursor.row, 0);
        let col_start = start + col;
        self.cells[col_start..start + cols].rotate_left(n);
        self.fill_blank(start + cols - n..start + cols);
        let row = self.cursor.row;
        self.sanitize_row(row);
        self.touch(row);
    }

    /// Blanks `n` characters from the cursor without shifting.
    pub(crate) fn erase_chars(&mut self, n: u16) {
        let col = usize::from(self.cursor.col);
        let n = usize::from(n).max(1).min(usize::from(self.cols) - col);
        let start = self.index(self.cursor.row, 0) + col;
        self.fill_blank(start..start + n);
        let row = self.cursor.row;
        self.sanitize_row(row);
        self.touch(row);
    }

    /// Inserts `n` blank lines at the cursor row inside the scroll region.
    pub(crate) fn insert_lines(&mut self, n: u16) {
        let row = self.cursor.row;
        if row < self.scroll_top || row > self.scroll_bottom {
            return;
        }
        let cols = usize::from(self.cols);
        let n = usize::from(n)
            .max(1)
            .min(usize::from(self.scroll_bottom - row + 1));
        let start = self.index(row, 0);
        let end = self.index(self.scroll_bottom + 1, 0);
        self.cells[start..end].rotate_right(n * cols);
        self.wrapped[usize::from(row)..=usize::from(self.scroll_bottom)].rotate_right(n);
        self.fill_blank(start..start + n * cols);
        self.wrapped[usize::from(row)..usize::from(row) + n].fill(false);
        let bottom = self.scroll_bottom;
        for damaged in row..=bottom {
            self.touch(damaged);
        }
    }

    /// Deletes `n` lines at the cursor row inside the scroll region.
    pub(crate) fn delete_lines(&mut self, n: u16) {
        let row = self.cursor.row;
        if row < self.scroll_top || row > self.scroll_bottom {
            return;
        }
        let cols = usize::from(self.cols);
        let n = usize::from(n)
            .max(1)
            .min(usize::from(self.scroll_bottom - row + 1));
        let start = self.index(row, 0);
        let end = self.index(self.scroll_bottom + 1, 0);
        self.cells[start..end].rotate_left(n * cols);
        self.wrapped[usize::from(row)..=usize::from(self.scroll_bottom)].rotate_left(n);
        self.fill_blank(end - n * cols..end);
        let bottom = usize::from(self.scroll_bottom);
        self.wrapped[bottom + 1 - n..=bottom].fill(false);
        let last = self.scroll_bottom;
        for damaged in row..=last {
            self.touch(damaged);
        }
    }

    // ---- erasing ---------------------------------------------------------

    /// Erases part of the current line (`EL`, mode 0/1/2).
    pub(crate) fn erase_line(&mut self, mode: u16) {
        let row = self.cursor.row;
        let col = usize::from(self.cursor.col);
        let cols = usize::from(self.cols);
        let start = self.index(row, 0);
        let blank = self.blank();
        match mode {
            0 => self.cells[start + col..start + cols].fill(blank),
            1 => self.cells[start..=start + col].fill(blank),
            2 => self.cells[start..start + cols].fill(blank),
            _ => {}
        }
        self.sanitize_row(row);
        self.touch(row);
    }

    /// Erases part of the screen (`ED`, mode 0/1/2) or everything including
    /// scrollback (mode 3, signalled by the return value).
    pub(crate) fn erase_display(&mut self, mode: u16) -> bool {
        let row = self.cursor.row;
        let rows = self.rows;
        match mode {
            0 => {
                self.erase_line(0);
                for r in row + 1..rows {
                    self.clear_row(r);
                    self.touch(r);
                }
                false
            }
            1 => {
                self.erase_line(1);
                for r in 0..row {
                    self.clear_row(r);
                    self.touch(r);
                }
                false
            }
            2 => {
                self.fill_blank(0..self.cells.len());
                self.mark_damaged();
                false
            }
            3 => true,
            _ => false,
        }
    }

    // ---- dump ------------------------------------------------------------

    /// Renders the screen as text for fixture tests: one line per row with
    /// trailing blanks trimmed, then the cursor, then styled cells.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        for row in 0..self.rows {
            for col in 0..self.cols {
                let cell = self.cell(row, col);
                if !cell.wide_tail {
                    out.push(cell.ch);
                    if let Some(extra) = &cell.extra {
                        out.push_str(extra);
                    }
                }
            }
            while out.ends_with(' ') {
                out.pop();
            }
            out.push('\n');
        }
        let _ = writeln!(out, "cursor: {};{}", self.cursor.row, self.cursor.col);
        for row in 0..self.rows {
            for col in 0..self.cols {
                let cell = self.cell(row, col);
                if cell.fg == Color::Default
                    && cell.bg == Color::Default
                    && cell.attrs == Attrs::default()
                {
                    continue;
                }
                let _ = writeln!(
                    out,
                    "{row},{col}: fg={} bg={} {}",
                    cell.fg.display(),
                    cell.bg.display(),
                    cell.attrs.display()
                );
            }
        }
        for row in 0..self.rows {
            for col in 0..self.cols {
                let cell = self.cell(row, col);
                let Some(link) = cell.hyperlink() else {
                    continue;
                };
                match link.id() {
                    Some(id) => {
                        let _ = writeln!(out, "{row},{col}: link={} id={id}", link.uri());
                    }
                    None => {
                        let _ = writeln!(out, "{row},{col}: link={}", link.uri());
                    }
                }
            }
        }
        out
    }
}

/// A cell that starts a wide (2-column) character.
fn is_wide_lead(cell: &Cell) -> bool {
    !cell.wide_tail && cell.width == 2
}

/// Regional indicator symbols pair into flag emoji clusters.
fn is_regional_indicator(ch: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch)
}

/// Fitzpatrick skin-tone modifiers extend emoji clusters.
fn is_emoji_modifier(ch: char) -> bool {
    ('\u{1F3FB}'..='\u{1F3FF}').contains(&ch)
}

/// Default tab stops: one every 8 columns.
fn default_tabs(cols: u16) -> Vec<bool> {
    (0..cols).map(|col| col % 8 == 0).collect()
}

/// Maps an ASCII character through the DEC Special Graphics charset (line
/// drawing), leaving unmapped characters alone.
fn special_graphics(ch: char) -> char {
    match ch {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::Screen;

    #[test]
    fn writing_wraps_at_the_margin() {
        let mut screen = Screen::new(3, 2);
        for ch in "abcdef".chars() {
            screen.put_char(ch, true);
        }
        assert_eq!(screen.dump(), "abc\ndef\ncursor: 1;2\n");
    }

    #[test]
    fn scroll_moves_top_row_out() {
        let mut screen = Screen::new(4, 2);
        for ch in "abcdefgh".chars() {
            screen.put_char(ch, true);
        }
        // The 9th character wraps past the bottom and scrolls "abcd" out.
        let leaving = screen.put_char('i', true);
        let text: String = leaving.unwrap().cells.iter().map(|cell| cell.ch).collect();
        assert_eq!(text, "abcd");
        assert_eq!(screen.dump(), "efgh\ni\ncursor: 1;1\n");
    }

    #[test]
    fn wide_chars_take_two_cells() {
        let mut screen = Screen::new(4, 1);
        screen.put_char('宽', true);
        screen.put_char('a', true);
        assert_eq!(screen.cell(0, 0).ch, '宽');
        assert!(screen.cell(0, 1).wide_tail);
        assert_eq!(screen.cell(0, 2).ch, 'a');
    }

    #[test]
    fn scroll_region_limits_movement() {
        let mut screen = Screen::new(10, 5);
        screen.set_scroll_region(1, 3);
        screen.goto(2, 0);
        screen.move_up(10);
        assert_eq!(screen.cursor().row, 1);
        screen.move_down(10);
        assert_eq!(screen.cursor().row, 3);
    }

    #[test]
    fn damage_tracks_written_and_cursor_rows() {
        let mut screen = Screen::new(4, 3);
        assert!(screen.damage().is_full());
        screen.clear_damage();
        assert!(screen.damage().is_empty());
        assert_eq!(screen.damage().changed_rows().count(), 0);

        screen.put_char('a', true);
        let damage = screen.damage();
        assert!(!damage.is_full());
        assert!(damage.includes(0));
        assert!(!damage.includes(1));
        assert!(!damage.includes(2));

        screen.clear_damage();
        screen.goto(2, 1);
        let damage = screen.damage();
        assert!(damage.includes(0), "the old cursor row is redrawn");
        assert!(damage.includes(2), "the new cursor row is redrawn");
        assert!(!damage.includes(1));
    }

    #[test]
    fn damage_covers_scrolling_and_edits() {
        let mut screen = Screen::new(4, 4);
        screen.goto(3, 0);
        screen.clear_damage();
        screen.line_feed();
        let damage = screen.damage();
        assert!(
            damage.changed_rows().eq(0..4),
            "a full scroll damages every row"
        );

        screen.clear_damage();
        screen.erase_line(2);
        let damage = screen.damage();
        assert!(damage.includes(3));
        assert!(!damage.includes(0));
    }
}
