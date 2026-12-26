//! The `Terminal`: VT parser plus primary/alternate screens and scrollback.

use std::rc::Rc;

use unicode_segmentation::UnicodeSegmentation;
use vte::{Params, Perform};

use crate::cell::{Cell, Color, Hyperlink, Pen, Underline};
use crate::clipboard::{
    ClipboardRequest, ClipboardTarget, MAX_CLIPBOARD_BASE64, MAX_CLIPBOARD_BYTES, decode_base64,
    encode_base64,
};
use crate::row::Row;
use crate::screen::{MouseMode, Screen};
use crate::scrollback::Scrollback;
use crate::selection::{Selection, SelectionKind};
use crate::view::Viewport;

/// Default scrollback cap: 10k lines.
pub const DEFAULT_SCROLLBACK: usize = 10_000;

/// Printable bytes buffered before flushing complete grapheme clusters.
/// Bounds the pending buffer for streams that never send a control byte.
const MAX_PENDING_BYTES: usize = 256;

/// Longest OSC 8 URI stored on cells; longer links close the current link.
const MAX_HYPERLINK_URI: usize = 2048;

/// Longest OSC 8 id parameter kept.
const MAX_HYPERLINK_ID: usize = 256;

/// Pending OSC 52 requests kept between frames; excess requests are dropped.
const MAX_PENDING_CLIPBOARD_REQUESTS: usize = 64;

/// Bound on buffered OSC bytes: enough for the largest accepted OSC 52.
const OSC_BUFFER_BYTES: usize = MAX_CLIPBOARD_BASE64 + 16;

/// Byte-level tracking of OSC strings so the vte parser's internal buffer
/// never receives more than [`OSC_BUFFER_BYTES`] content bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OscScan {
    #[default]
    Normal,
    /// Last fed byte was ESC; a leading `]` starts an OSC.
    Escape,
    /// Inside an OSC string; payload bytes buffered so far.
    OscString(usize),
    /// OSC payload exceeded [`OSC_BUFFER_BYTES`]; drop bytes until its end.
    Discarding,
}

fn is_osc_terminator(byte: u8) -> bool {
    matches!(byte, 0x07 | 0x18 | 0x1a | 0x1b)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WhichScreen {
    Primary,
    Alternate,
}

/// A complete terminal: feeds bytes in, tracks screen state, and queues
/// responses (cursor position reports, device attributes) for the pty.
pub struct Terminal {
    parser: vte::Parser,
    osc_scan: OscScan,
    /// True once the scanner dropped bytes of an oversized OSC; its dispatch
    /// is ignored so a truncated prefix cannot pass for the full string.
    osc_truncated: bool,
    primary: Screen,
    alternate: Screen,
    active: WhichScreen,
    scrollback: Scrollback,
    title: String,
    cwd: Option<String>,
    responses: Vec<u8>,
    /// Printable text accumulated until it can be split into grapheme
    /// clusters and written to the active screen.
    pending: String,
    /// Last grapheme written, repeated by `REP` (`CSI Ps b`).
    last_grapheme: String,
    /// Icon label (OSC 0/1); reported by xterm window operations.
    icon_title: String,
    /// Saved title pairs for xterm push/pop title operations.
    title_stack: Vec<TitleStackEntry>,
    /// Lines scrolled back from the live bottom of the primary screen.
    scroll_offset: usize,
    /// Active text selection in history coordinates.
    selection: Option<Selection>,
    /// OSC 52 clipboard operations waiting for the app to apply them.
    clipboard_requests: Vec<ClipboardRequest>,
}

impl Terminal {
    /// Creates a terminal of `cols`x`rows` with a bounded scrollback.
    pub fn new(cols: u16, rows: u16, scrollback_limit: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            osc_scan: OscScan::Normal,
            osc_truncated: false,
            primary: Screen::new(cols, rows),
            alternate: Screen::new(cols, rows),
            active: WhichScreen::Primary,
            scrollback: Scrollback::new(scrollback_limit),
            title: String::new(),
            cwd: None,
            responses: Vec::new(),
            pending: String::new(),
            last_grapheme: String::new(),
            icon_title: String::new(),
            title_stack: Vec::new(),
            scroll_offset: 0,
            selection: None,
            clipboard_requests: Vec::new(),
        }
    }

    /// Feeds raw pty bytes through the VT parser.
    ///
    /// The parser must persist across calls (an escape sequence can be split
    /// between pty chunks), but it and the terminal state are both fields of
    /// `self`: take it out, drive it with `&mut self`, put it back.
    /// New output snaps the scrollback view to the live bottom.
    pub fn advance(&mut self, bytes: &[u8]) {
        let mut parser = std::mem::replace(&mut self.parser, vte::Parser::new());
        self.feed_parser(&mut parser, bytes);
        self.parser = parser;
        // Show trailing printable text immediately; clusters split across
        // reads are rejoined by the screen's continuation handling.
        self.flush_pending();
        if !bytes.is_empty() {
            self.scroll_to_bottom();
        }
    }

    /// Feeds parser input in bounded pieces, dropping OSC payload beyond
    /// [`OSC_BUFFER_BYTES`] until its terminator so vte's buffer stays bounded.
    fn feed_parser(&mut self, parser: &mut vte::Parser, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            match self.osc_scan {
                OscScan::Normal => {
                    let Some(escape) = bytes.iter().position(|&byte| byte == 0x1b) else {
                        parser.advance(self, bytes);
                        break;
                    };
                    if escape > 0 {
                        parser.advance(self, &bytes[..escape]);
                        bytes = &bytes[escape..];
                        continue;
                    }
                    if bytes.len() >= 2 && bytes[1] == b']' {
                        parser.advance(self, &bytes[..2]);
                        self.osc_scan = OscScan::OscString(0);
                        bytes = &bytes[2..];
                    } else {
                        parser.advance(self, &bytes[..1]);
                        self.osc_scan = OscScan::Escape;
                        bytes = &bytes[1..];
                    }
                }
                OscScan::Escape => {
                    if bytes[0] == b']' {
                        parser.advance(self, &bytes[..1]);
                        self.osc_scan = OscScan::OscString(0);
                        bytes = &bytes[1..];
                    } else {
                        self.osc_scan = OscScan::Normal;
                    }
                }
                OscScan::OscString(len) => {
                    let terminator = bytes
                        .iter()
                        .position(|&byte| is_osc_terminator(byte))
                        .unwrap_or(bytes.len());
                    let room = OSC_BUFFER_BYTES.saturating_sub(len);
                    let take = terminator.min(room);
                    if take > 0 {
                        parser.advance(self, &bytes[..take]);
                        bytes = &bytes[take..];
                    }
                    if take < terminator {
                        self.osc_truncated = true;
                        self.osc_scan = OscScan::Discarding;
                    } else if bytes.is_empty() {
                        self.osc_scan = OscScan::OscString(len + take);
                        break;
                    } else {
                        let terminator = bytes[0];
                        parser.advance(self, &bytes[..1]);
                        self.osc_scan = if terminator == 0x1b {
                            OscScan::Escape
                        } else {
                            OscScan::Normal
                        };
                        bytes = &bytes[1..];
                    }
                }
                OscScan::Discarding => {
                    let Some(terminator) = bytes.iter().position(|&byte| is_osc_terminator(byte))
                    else {
                        break;
                    };
                    let byte = bytes[terminator];
                    parser.advance(self, &bytes[terminator..=terminator]);
                    self.osc_scan = if byte == 0x1b {
                        OscScan::Escape
                    } else {
                        OscScan::Normal
                    };
                    bytes = &bytes[terminator + 1..];
                }
            }
        }
    }

    /// Writes any buffered printable text, one grapheme cluster per cell.
    fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.pending);
        let autowrap = self.active().modes().autowrap;
        for cluster in pending.graphemes(true) {
            self.last_grapheme.clear();
            self.last_grapheme.push_str(cluster);
            let scrolled = self.active_mut().put_cluster(cluster, autowrap);
            self.after_scroll(scrolled);
        }
        pending.clear();
        self.pending = pending;
    }

    /// Repeats the last grapheme cluster (`REP`, `CSI Ps b`).
    fn repeat_last(&mut self, count: u16) {
        if self.last_grapheme.is_empty() {
            return;
        }
        let cluster = self.last_grapheme.clone();
        let autowrap = self.active().modes().autowrap;
        for _ in 0..count.max(1) {
            let scrolled = self.active_mut().put_cluster(&cluster, autowrap);
            self.after_scroll(scrolled);
        }
    }

    /// The screen currently displayed (what renderers read).
    pub fn screen(&self) -> &Screen {
        self.active()
    }

    /// Clears damage on the active screen once a frame has been drawn.
    pub fn clear_damage(&mut self) {
        self.active_mut().clear_damage();
    }

    /// Lines that scrolled off the primary screen.
    pub fn scrollback(&self) -> &Scrollback {
        &self.scrollback
    }

    /// Window title from OSC 0/2.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Icon label from OSC 0/1 (used by the xterm icon-title queries).
    pub fn icon_title(&self) -> &str {
        &self.icon_title
    }

    /// Working directory reported by the shell via OSC 7.
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Bytes to send back to the application (DSR/DA responses).
    pub fn responses(&self) -> &[u8] {
        &self.responses
    }

    /// Clears the response queue once the caller wrote it to the pty.
    pub fn clear_responses(&mut self) {
        self.responses.clear();
    }

    // ---- scrollback view -------------------------------------------------

    /// Lines scrolled back from the live bottom (0 = live screen).
    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset.min(self.max_scroll_offset())
    }

    /// The most lines the current screen can scroll back (0 on the alternate
    /// screen, which has no history).
    fn max_scroll_offset(&self) -> usize {
        if self.active == WhichScreen::Primary {
            self.scrollback.len()
        } else {
            0
        }
    }

    fn set_scroll_offset(&mut self, offset: usize) -> bool {
        let offset = offset.min(self.max_scroll_offset());
        if offset == self.scroll_offset {
            return false;
        }
        self.scroll_offset = offset;
        self.active_mut().mark_damaged();
        true
    }

    /// Scrolls the view up by `lines` (toward older history).
    pub fn scroll_view_up(&mut self, lines: usize) -> bool {
        let target = self.scroll_offset().saturating_add(lines);
        self.set_scroll_offset(target)
    }

    /// Scrolls the view down by `lines` (back toward the live bottom).
    pub fn scroll_view_down(&mut self, lines: usize) -> bool {
        let target = self.scroll_offset().saturating_sub(lines);
        self.set_scroll_offset(target)
    }

    /// Scrolls to the oldest available history line.
    pub fn scroll_to_top(&mut self) -> bool {
        self.set_scroll_offset(usize::MAX)
    }

    /// Snaps the view to the live bottom.
    pub fn scroll_to_bottom(&mut self) -> bool {
        self.set_scroll_offset(0)
    }

    /// Whether the alternate screen is active.
    pub fn is_alternate_screen(&self) -> bool {
        self.active == WhichScreen::Alternate
    }

    /// A read-only snapshot of the visible rows (with scrollback offset,
    /// selection highlighting and cursor visibility applied).
    pub fn viewport(&self) -> Viewport<'_> {
        Viewport::new(self)
    }

    // ---- selection -------------------------------------------------------

    /// The active selection, if any.
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    fn set_selection(&mut self, selection: Option<Selection>) -> bool {
        if self.selection == selection {
            return false;
        }
        self.selection = selection;
        self.active_mut().mark_damaged();
        true
    }

    /// Starts a linear (drag) selection at visible cell `(row, col)`.
    pub fn selection_start(&mut self, row: u16, col: u16) -> bool {
        let Some(position) = self.viewport().history_position(row, col) else {
            return false;
        };
        self.set_selection(Some(Selection::new(
            position,
            position,
            SelectionKind::Linear,
        )))
    }

    /// Selects the word under visible cell `(row, col)` (double click).
    pub fn selection_word(&mut self, row: u16, col: u16) -> bool {
        let Some(position) = self.viewport().history_position(row, col) else {
            return false;
        };
        self.set_selection(Some(Selection::new(
            position,
            position,
            SelectionKind::Word,
        )))
    }

    /// Selects the whole line under visible cell `(row, col)` (triple click).
    pub fn selection_line(&mut self, row: u16, col: u16) -> bool {
        let Some(position) = self.viewport().history_position(row, col) else {
            return false;
        };
        self.set_selection(Some(Selection::new(
            position,
            position,
            SelectionKind::Line,
        )))
    }

    /// Moves the selection head to visible cell `(row, col)`.
    pub fn selection_extend(&mut self, row: u16, col: u16) -> bool {
        let Some(position) = self.viewport().history_position(row, col) else {
            return false;
        };
        let Some(mut selection) = self.selection else {
            return false;
        };
        if !selection.set_head(position) {
            return false;
        }
        self.set_selection(Some(selection))
    }

    /// Clears any active selection.
    pub fn clear_selection(&mut self) -> bool {
        self.set_selection(None)
    }

    /// Copies the selected cells as plain text (trailing spaces trimmed,
    /// soft-wrapped rows joined without a newline).
    pub fn selection_text(&self) -> Option<String> {
        self.viewport().selection_text()
    }

    // ---- OSC 52 clipboard requests ---------------------------------------

    /// Clipboard operations requested by applications since the last
    /// [`Self::clear_clipboard_requests`].
    pub fn clipboard_requests(&self) -> &[ClipboardRequest] {
        &self.clipboard_requests
    }

    /// Drops pending clipboard requests once the app applied or denied them.
    pub fn clear_clipboard_requests(&mut self) {
        self.clipboard_requests.clear();
    }

    fn push_clipboard_request(&mut self, request: ClipboardRequest) {
        if self.clipboard_requests.len() < MAX_PENDING_CLIPBOARD_REQUESTS {
            self.clipboard_requests.push(request);
        }
    }

    /// Queues an OSC 52 reply carrying `data` for `target` (used to answer
    /// clipboard queries; the app still decides whether the policy allows it).
    pub fn clipboard_response(&mut self, target: ClipboardTarget, data: &[u8]) {
        self.responses.extend_from_slice(b"\x1b]52;");
        self.responses
            .push(u8::try_from(target.code()).unwrap_or(b'c'));
        self.responses.push(b';');
        self.responses
            .extend_from_slice(encode_base64(data).as_bytes());
        self.responses.extend_from_slice(b"\x1b\\");
    }

    /// Resizes the terminal.
    ///
    /// The primary screen is reflowed: soft-wrapped lines are rewrapped to
    /// the new width, pulling rows from or pushing rows to scrollback so the
    /// content and the cursor stay visible. The alternate screen is only
    /// clamped/expanded, since full-screen applications redraw themselves
    /// after a resize.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        // Selection positions are tied to the old layout and reflow; clear it
        // rather than guess where the selected cells moved.
        self.selection = None;
        self.alternate.resize(cols, rows);
        self.reflow_primary(cols, rows);
        let max_offset = self.max_scroll_offset();
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }

    /// Rewraps the primary screen and its scrollback around soft wraps.
    fn reflow_primary(&mut self, cols: u16, rows: u16) {
        let old_cols = usize::from(self.primary.cols());
        let cursor_index = self.scrollback.len() + usize::from(self.primary.cursor().row);
        let cursor_col = usize::from(self.primary.cursor().col);
        let cursor_pending = self.primary.wrap_pending();

        // All rows, oldest first: scrollback, then the screen.
        let mut all: Vec<Row> = (0..self.scrollback.len())
            .filter_map(|index| self.scrollback.line(index).cloned())
            .collect();
        self.scrollback.clear();
        all.extend(self.primary.to_rows());

        // Trailing blank rows below the cursor would push real content into
        // scrollback when shrinking; drop them (they are re-added later).
        let mut keep = all.len();
        while keep > cursor_index + 1 && all[keep - 1].is_blank() && !all[keep - 1].wrapped {
            keep -= 1;
        }
        all.truncate(keep);

        let width = usize::from(cols);
        let mut rewrapped: Vec<Row> = Vec::with_capacity(all.len());
        let mut new_cursor = (0usize, 0usize, false);
        let mut index = 0;
        while index < all.len() {
            let start = index;
            // Join soft-wrapped rows into one logical line.
            let mut line: Vec<Cell> = Vec::new();
            loop {
                line.extend_from_slice(&all[index].cells);
                if all[index].wrapped && index + 1 < all.len() {
                    index += 1;
                } else {
                    break;
                }
            }
            let cursor_offset = (start..=index)
                .contains(&cursor_index)
                .then(|| {
                    (cursor_index - start) * old_cols + cursor_col + usize::from(cursor_pending)
                })
                .map(|offset| offset.min(line.len()));

            // Trailing blanks are padding, not content, but cells up to a
            // pending-wrap cursor keep the space it just filled.
            let keep = if cursor_pending {
                cursor_offset.unwrap_or(0)
            } else {
                0
            };
            while line.len() > keep && line.last().is_some_and(Cell::is_blank) {
                line.pop();
            }

            if let Some(position) = layout_line(&mut rewrapped, &line, width, cursor_offset) {
                new_cursor = position;
            }
            index += 1;
        }

        // Keep the last `rows` rows on screen; older ones return to
        // scrollback. Shrinking therefore never hides the cursor.
        let screen_rows = usize::from(rows);
        let (mut cursor_row, cursor_col, cursor_wrap_pending) = new_cursor;
        if rewrapped.len() > screen_rows {
            let excess = rewrapped.len() - screen_rows;
            let drained: Vec<Row> = rewrapped.drain(..excess).collect();
            for row in drained {
                self.push_scrollback(row);
            }
            cursor_row = cursor_row.saturating_sub(excess);
        }
        while rewrapped.len() < screen_rows {
            rewrapped.push(Row::new(vec![Cell::default(); width], false));
        }
        let cursor_row = u16::try_from(cursor_row.min(screen_rows - 1)).unwrap_or(0);
        let cursor_col = u16::try_from(cursor_col).unwrap_or(0);
        self.primary.set_content(
            cols,
            rows,
            rewrapped,
            cursor_row,
            cursor_col,
            cursor_wrap_pending,
        );
    }

    fn active(&self) -> &Screen {
        match self.active {
            WhichScreen::Primary => &self.primary,
            WhichScreen::Alternate => &self.alternate,
        }
    }

    fn active_mut(&mut self) -> &mut Screen {
        match self.active {
            WhichScreen::Primary => &mut self.primary,
            WhichScreen::Alternate => &mut self.alternate,
        }
    }

    /// Moves rows that scrolled off the primary screen into scrollback.
    fn after_scroll(&mut self, scrolled: impl IntoIterator<Item = Row>) {
        if self.active == WhichScreen::Primary {
            for row in scrolled {
                self.push_scrollback(row);
            }
        }
    }

    /// Pushes one scrollback line, keeping the selection aligned when the
    /// oldest line is evicted.
    fn push_scrollback(&mut self, row: Row) {
        if !self.scrollback.push(row) {
            return;
        }
        let keep = match &mut self.selection {
            Some(selection) => selection.on_evict(1),
            None => true,
        };
        if !keep {
            self.selection = None;
        }
    }

    /// Copies terminal-global state (modes, pen, cursor) between screens.
    fn carry_state(from: &Screen, to: &mut Screen) {
        *to.modes_mut() = *from.modes();
        *to.pen_mut() = from.pen().clone();
        to.copy_cursor_from(from);
    }

    fn enter_alternate(&mut self, clear: bool, save_cursor: bool) {
        if self.active == WhichScreen::Alternate {
            return;
        }
        if save_cursor {
            self.primary.save_cursor();
        }
        Self::carry_state(&self.primary, &mut self.alternate);
        if clear {
            self.alternate.clear();
        }
        self.active = WhichScreen::Alternate;
        self.alternate.mark_damaged();
        self.selection = None;
        self.scroll_offset = 0;
    }

    fn leave_alternate(&mut self, restore_cursor: bool, clear: bool) {
        if self.active == WhichScreen::Primary {
            return;
        }
        Self::carry_state(&self.alternate, &mut self.primary);
        self.active = WhichScreen::Primary;
        self.primary.mark_damaged();
        self.selection = None;
        self.scroll_offset = 0;
        if restore_cursor {
            self.primary.restore_cursor();
        }
        if clear {
            self.alternate.clear();
        }
    }

    /// Full reset (`RIS`).
    fn reset(&mut self) {
        let (cols, rows) = (self.primary.cols(), self.primary.rows());
        self.primary = Screen::new(cols, rows);
        self.alternate = Screen::new(cols, rows);
        self.active = WhichScreen::Primary;
        self.scrollback.clear();
        self.title.clear();
        self.icon_title.clear();
        self.title_stack.clear();
        self.cwd = None;
        self.responses.clear();
        self.pending.clear();
        self.last_grapheme.clear();
        self.scroll_offset = 0;
        self.selection = None;
        self.clipboard_requests.clear();
    }

    /// Fills the screen with `E` (`DECALN`), used by terminal tests.
    fn alignment_test(&mut self) {
        self.active_mut().fill_with('E');
    }

    /// Answers a device status report: `5` = OK, `6` = cursor position.
    fn device_status(&mut self, mode: u16) {
        match mode {
            5 => self.responses.extend_from_slice(b"\x1b[0n"),
            6 => {
                let cursor = self.active().cursor();
                let (row, col) = if self.active().modes().origin {
                    let top = self.active().scroll_region().0;
                    (cursor.row.saturating_sub(top), cursor.col)
                } else {
                    (cursor.row, cursor.col)
                };
                self.responses
                    .extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            _ => {}
        }
    }

    /// Soft terminal reset (`DECSTR`).
    fn soft_reset(&mut self) {
        self.active_mut().soft_reset();
    }

    /// Answers `DECRQCRA` (`CSI Pid ; Pp ; Pt ; Pl ; Pb ; Pr * y`) with the
    /// 16-bit sum of the character codes in the inclusive rectangle.
    fn report_checksum(&mut self, values: &[&[u16]]) {
        let nth = |index: usize, default: u16| -> u16 {
            values
                .get(index)
                .and_then(|group| group.first())
                .copied()
                .unwrap_or(default)
        };
        let id = nth(0, 0);
        let rows = self.active().rows();
        let cols = self.active().cols();
        let top = nth(2, 1).saturating_sub(1).min(rows.saturating_sub(1));
        let left = nth(3, 1).saturating_sub(1).min(cols.saturating_sub(1));
        let bottom = nth(4, rows)
            .saturating_sub(1)
            .clamp(top, rows.saturating_sub(1));
        let right = nth(5, cols)
            .saturating_sub(1)
            .clamp(left, cols.saturating_sub(1));
        let mut checksum: u32 = 0;
        for row in top..=bottom {
            let cells = self.active().row_cells(row);
            for cell in &cells[usize::from(left)..=usize::from(right)] {
                if !cell.wide_tail {
                    checksum = checksum.wrapping_add(u32::from(cell.ch as u16));
                }
            }
        }
        self.responses
            .extend_from_slice(format!("\x1bP{id}!~{:04X}\x1b\\", checksum & 0xffff).as_bytes());
    }

    /// Answers the xterm window operations that only need terminal state.
    ///
    /// Pixel geometry and window position/state belong to the windowing
    /// layer, so those operations are deliberately ignored here.
    fn window_op(&mut self, values: &[&[u16]]) {
        let op = values
            .first()
            .and_then(|group| group.first())
            .copied()
            .unwrap_or(0);
        let sub = values
            .get(1)
            .and_then(|group| group.first())
            .copied()
            .unwrap_or(0);
        let rows = self.active().rows();
        let cols = self.active().cols();
        match op {
            // Report text-area size (18) and screen size (19) in characters.
            18 => self
                .responses
                .extend_from_slice(format!("\x1b[8;{rows};{cols}t").as_bytes()),
            19 => self
                .responses
                .extend_from_slice(format!("\x1b[9;{rows};{cols}t").as_bytes()),
            // Report icon label (20) and window title (21) as OSC strings.
            20 => {
                self.responses.extend_from_slice(b"\x1b]L");
                self.responses.extend_from_slice(self.icon_title.as_bytes());
                self.responses.extend_from_slice(b"\x1b\\");
            }
            21 => {
                self.responses.extend_from_slice(b"\x1b]l");
                self.responses.extend_from_slice(self.title.as_bytes());
                self.responses.extend_from_slice(b"\x1b\\");
            }
            // Push/pop icon and window title pairs (22/23).
            22 => {
                let entry = match sub {
                    1 => TitleStackEntry {
                        window: None,
                        icon: Some(self.icon_title.clone()),
                    },
                    2 => TitleStackEntry {
                        window: Some(self.title.clone()),
                        icon: None,
                    },
                    _ => TitleStackEntry {
                        window: Some(self.title.clone()),
                        icon: Some(self.icon_title.clone()),
                    },
                };
                if self.title_stack.len() >= 16 {
                    self.title_stack.remove(0);
                }
                self.title_stack.push(entry);
            }
            23 => self.pop_titles(sub),
            _ => {}
        }
    }

    /// Pops titles pushed by `CSI 22 t`; `sub` 0 both, 1 icon, 2 window.
    fn pop_titles(&mut self, sub: u16) {
        let mut want_window = sub != 1;
        let mut want_icon = sub != 2;
        while (want_window || want_icon) && !self.title_stack.is_empty() {
            let Some(entry) = self.title_stack.pop() else {
                break;
            };
            if want_window && let Some(window) = entry.window {
                self.title = window;
                want_window = false;
            }
            if want_icon && let Some(icon) = entry.icon {
                self.icon_title = icon;
                want_icon = false;
            }
        }
    }

    /// Handles `SGR` (`CSI ... m`). SGR never changes the active OSC 8 link.
    fn sgr(&mut self, params: &Params) {
        let pen = self.active_mut().pen_mut();
        if params.is_empty() {
            reset_pen(pen);
            return;
        }
        let groups: Vec<&[u16]> = params.iter().collect();
        let mut index = 0;
        while index < groups.len() {
            let group = groups[index];
            let code = group.first().copied().unwrap_or(0);
            match code {
                0 => reset_pen(pen),
                1 => pen.attrs.bold = true,
                2 => pen.attrs.dim = true,
                3 => pen.attrs.italic = true,
                4 => pen.attrs.underline = underline_style(group),
                7 => pen.attrs.reverse = true,
                9 => pen.attrs.strikethrough = true,
                21 | 22 => {
                    pen.attrs.bold = false;
                    pen.attrs.dim = false;
                }
                23 => pen.attrs.italic = false,
                24 => pen.attrs.underline = Underline::None,
                27 => pen.attrs.reverse = false,
                29 => pen.attrs.strikethrough = false,
                30..=37 => pen.fg = Color::Indexed(u8::try_from(code - 30).unwrap_or(0)),
                39 => pen.fg = Color::Default,
                40..=47 => pen.bg = Color::Indexed(u8::try_from(code - 40).unwrap_or(0)),
                49 => pen.bg = Color::Default,
                90..=97 => pen.fg = Color::Indexed(u8::try_from(code - 90 + 8).unwrap_or(0)),
                100..=107 => pen.bg = Color::Indexed(u8::try_from(code - 100 + 8).unwrap_or(0)),
                38 | 48 => {
                    let target = if code == 38 { &mut pen.fg } else { &mut pen.bg };
                    if group.len() > 1 {
                        // Colon form: parameters live in subparams.
                        apply_extended_color(&group[1..], target);
                    } else {
                        // Semicolon form: parameters are separate groups, and
                        // at most `5;n` or `2;r;g;b` belong to this color.
                        let rest: Vec<u16> = groups[index + 1..]
                            .iter()
                            .take(4)
                            .filter_map(|group| group.first().copied())
                            .collect();
                        index += apply_extended_color(&rest, target);
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }

    /// Applies `DECSET`/`DECRST` (`CSI ? ... h/l` and the ANSI `CSI ... h/l`).
    fn set_modes(&mut self, values: &[&[u16]], enable: bool, private: Option<u8>) {
        for group in values {
            let mode = group.first().copied().unwrap_or(0);
            if private != Some(b'?') {
                match mode {
                    4 => self.active_mut().modes_mut().insert_mode = enable,
                    20 => self.active_mut().modes_mut().linefeed_mode = enable,
                    _ => {}
                }
                continue;
            }
            match mode {
                1 => self.active_mut().modes_mut().app_cursor = enable,
                6 => {
                    self.active_mut().modes_mut().origin = enable;
                    let row = if enable {
                        self.active().scroll_region().0
                    } else {
                        0
                    };
                    self.active_mut().goto(row, 0);
                }
                7 => self.active_mut().modes_mut().autowrap = enable,
                12 => {
                    self.active_mut().modes_mut().cursor_blink = enable;
                    self.active_mut().touch_cursor();
                }
                25 => {
                    self.active_mut().modes_mut().cursor_visible = enable;
                    self.active_mut().touch_cursor();
                }
                47 => {
                    if enable {
                        self.enter_alternate(false, false);
                    } else {
                        self.leave_alternate(false, false);
                    }
                }
                1047 => {
                    if enable {
                        self.enter_alternate(false, false);
                    } else {
                        self.leave_alternate(false, true);
                    }
                }
                1000 => self.set_mouse(MouseMode::Press, enable),
                1002 => self.set_mouse(MouseMode::Drag, enable),
                1003 => self.set_mouse(MouseMode::Motion, enable),
                1004 => self.active_mut().modes_mut().focus_events = enable,
                1006 => self.active_mut().modes_mut().mouse_sgr = enable,
                1048 => {
                    if enable {
                        self.active_mut().save_cursor();
                    } else {
                        self.active_mut().restore_cursor();
                    }
                }
                1049 => {
                    if enable {
                        self.enter_alternate(true, true);
                    } else {
                        self.leave_alternate(true, true);
                    }
                }
                2004 => self.active_mut().modes_mut().bracketed_paste = enable,
                _ => {}
            }
        }
    }

    /// Enables a mouse protocol, or turns off the one currently active.
    fn set_mouse(&mut self, mode: MouseMode, enable: bool) {
        let modes = self.active_mut().modes_mut();
        if enable {
            modes.mouse = mode;
        } else if modes.mouse == mode {
            modes.mouse = MouseMode::Off;
        }
    }

    /// Handles private CSI sequences with explicit meaning here.
    fn csi_private(&mut self, private: u8, action: char, values: &[&[u16]]) {
        match (private, action) {
            (b'?', 'h') => self.set_modes(values, true, Some(b'?')),
            (b'?', 'l') => self.set_modes(values, false, Some(b'?')),
            (b'?', 'c') => self.responses.extend_from_slice(b"\x1b[?6c"),
            (b'!', 'p') => self.soft_reset(),
            (b'*', 'y') => self.report_checksum(values),
            _ => {}
        }
    }
}

/// Resets SGR attributes, colors and underline style while keeping the
/// active OSC 8 hyperlink (links are independent of SGR).
fn reset_pen(pen: &mut Pen) {
    let link = pen.link.take();
    *pen = Pen::default();
    pen.link = link;
}

/// One pushed icon/window title pair.
#[derive(Debug)]
struct TitleStackEntry {
    window: Option<String>,
    icon: Option<String>,
}

/// Extracts the `id=` parameter from an OSC 8 parameter string, bounded in
/// length; anything else in the parameter string is ignored.
fn hyperlink_id(params: &[u8]) -> Option<String> {
    if params.len() > 1024 {
        return None;
    }
    let text = String::from_utf8_lossy(params);
    text.split(':').find_map(|part| {
        let value = part.strip_prefix("id=")?;
        (!value.is_empty() && value.len() <= MAX_HYPERLINK_ID).then(|| value.to_string())
    })
}

/// Decodes the underline style from an `SGR 4` parameter group.
///
/// Both `4` (plain) and the colon form `4:1`..`4:5` are accepted; `4:0`
/// turns underlining off.
fn underline_style(group: &[u16]) -> Underline {
    match group.get(1).copied().unwrap_or(1) {
        0 => Underline::None,
        2 => Underline::Double,
        3 => Underline::Curly,
        4 => Underline::Dotted,
        5 => Underline::Dashed,
        _ => Underline::Single,
    }
}

/// Lays one logical line out into rows of `width`, appending them to `rows`.
///
/// Never splits a wide character: if only one column is left before a
/// two-column glyph, the row is padded and the glyph starts the next one.
/// Returns the new position `(row, col, wrap_pending)` of the cell at index
/// `cursor` (or of the end position when `cursor` is at/past the line length).
fn layout_line(
    rows: &mut Vec<Row>,
    line: &[Cell],
    width: usize,
    cursor: Option<usize>,
) -> Option<(usize, usize, bool)> {
    let mut cursor_pos = None;
    if line.is_empty() {
        rows.push(Row::new(vec![Cell::default(); width], false));
        return cursor.map(|_| (rows.len() - 1, 0, false));
    }

    // A wide character cannot fit in a one-column terminal; degrade it to
    // blanks (indices, and therefore the cursor, stay put).
    let degraded;
    let line: &[Cell] = if width < 2 {
        degraded = line
            .iter()
            .map(|cell| {
                if cell.wide_tail || cell.width == 2 {
                    Cell::default()
                } else {
                    cell.clone()
                }
            })
            .collect::<Vec<Cell>>();
        &degraded
    } else {
        line
    };

    let mut current: Vec<Cell> = Vec::with_capacity(width);
    for (index, cell) in line.iter().enumerate() {
        // Keep wide characters whole.
        if cell.width == 2 && !cell.wide_tail && current.len() + 1 == width {
            current.push(Cell::default());
            rows.push(Row::new(std::mem::take(&mut current), true));
        }
        if cursor == Some(index) {
            cursor_pos = Some((rows.len(), current.len(), false));
        }
        current.push(cell.clone());
        if current.len() == width {
            rows.push(Row::new(std::mem::take(&mut current), true));
        }
    }

    if let Some(offset) = cursor
        && offset >= line.len()
    {
        // One past the last cell is a valid cursor position; when the row is
        // full the cursor stays on its last column (pending wrap).
        cursor_pos = Some(if current.is_empty() {
            (rows.len() - 1, width - 1, true)
        } else {
            (rows.len(), current.len(), false)
        });
    }

    if !current.is_empty() {
        current.resize(width, Cell::default());
        rows.push(Row::new(current, false));
    }
    if let Some(last) = rows.last_mut() {
        last.wrapped = false;
    }
    cursor_pos
}

impl Perform for Terminal {
    fn print(&mut self, ch: char) {
        let translated = self.active().translate(ch);
        self.pending.push(translated);
        if self.pending.len() >= MAX_PENDING_BYTES {
            self.flush_pending();
        }
    }

    fn execute(&mut self, byte: u8) {
        self.flush_pending();
        match byte {
            0x08 => self.active_mut().backspace(),
            0x09 => self.active_mut().tab(),
            0x0A..=0x0C => {
                let scrolled = self.active_mut().line_feed();
                self.after_scroll(scrolled);
                if self.active().modes().linefeed_mode {
                    self.active_mut().carriage_return();
                }
            }
            0x0D => self.active_mut().carriage_return(),
            // SO/SI switch between the G1 and G0 charsets.
            0x0E => self.active_mut().shift_charset(1),
            0x0F => self.active_mut().shift_charset(0),
            // BEL is ignored for now.
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.flush_pending();
        if ignore {
            return;
        }
        let private = intermediates.first().copied();
        let values: Vec<&[u16]> = params.iter().collect();
        let nth = |index: usize, default: u16| -> u16 {
            values
                .get(index)
                .and_then(|group| group.first())
                .copied()
                .unwrap_or(default)
        };
        let raw = |index: usize| -> u16 { nth(index, 0) };
        // Xterm treats a missing or zero count as 1 for movement commands.
        let count = |index: usize| -> u16 { nth(index, 1).max(1) };

        if let Some(private) = private {
            self.csi_private(private, action, &values);
            return;
        }
        match action {
            'A' => self.active_mut().move_up(count(0)),
            'B' | 'e' => self.active_mut().move_down(count(0)),
            'C' | 'a' => self.active_mut().move_right(count(0)),
            'D' => self.active_mut().move_left(count(0)),
            'E' => {
                self.active_mut().move_down(count(0));
                self.active_mut().carriage_return();
            }
            'F' => {
                self.active_mut().move_up(count(0));
                self.active_mut().carriage_return();
            }
            'G' | '`' => {
                let row = self.active().cursor().row;
                self.active_mut().goto(row, count(0) - 1);
            }
            'd' => {
                let col = self.active().cursor().col;
                self.active_mut().goto(count(0) - 1, col);
            }
            'H' | 'f' => {
                let origin = self.active().modes().origin;
                let mut row = count(0) - 1;
                if origin {
                    let (top, bottom) = self.active().scroll_region();
                    row = top.saturating_add(row).min(bottom);
                }
                self.active_mut().goto(row, count(1) - 1);
            }
            'I' => {
                for _ in 0..count(0) {
                    self.active_mut().tab();
                }
            }
            'Z' => {
                for _ in 0..count(0) {
                    self.active_mut().back_tab();
                }
            }
            'J' => {
                if self.active_mut().erase_display(raw(0)) {
                    self.scrollback.clear();
                    self.set_selection(None);
                    self.scroll_offset = 0;
                }
            }
            'K' => self.active_mut().erase_line(raw(0)),
            'X' => self.active_mut().erase_chars(count(0)),
            '@' => self.active_mut().insert_chars(count(0)),
            'P' => self.active_mut().delete_chars(count(0)),
            'b' => self.repeat_last(count(0)),
            'L' => self.active_mut().insert_lines(count(0)),
            'M' => self.active_mut().delete_lines(count(0)),
            'S' => {
                let scrolled = self.active_mut().scroll_up(count(0));
                self.after_scroll(scrolled);
            }
            'T' => self.active_mut().scroll_down(count(0)),
            'r' => {
                let top = count(0) - 1;
                let bottom = match values.get(1).and_then(|group| group.first()) {
                    Some(&n) if n != 0 => n - 1,
                    _ => self.active().rows() - 1,
                };
                self.active_mut().set_scroll_region(top, bottom);
            }
            'm' => self.sgr(params),
            'h' => self.set_modes(&values, true, None),
            'l' => self.set_modes(&values, false, None),
            's' => self.active_mut().save_cursor(),
            'u' => self.active_mut().restore_cursor(),
            'g' => match raw(0) {
                3 => self.active_mut().clear_all_tab_stops(),
                _ => self.active_mut().clear_tab_stop(),
            },
            'n' => self.device_status(raw(0)),
            'c' => self.responses.extend_from_slice(b"\x1b[?6c"),
            't' => self.window_op(&values),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        self.flush_pending();
        if ignore {
            return;
        }
        match (intermediates.first().copied(), byte) {
            (None, b'7') => self.active_mut().save_cursor(),
            (None, b'8') => self.active_mut().restore_cursor(),
            (None, b'D') => {
                let scrolled = self.active_mut().line_feed();
                self.after_scroll(scrolled);
            }
            (None, b'E') => {
                let scrolled = self.active_mut().line_feed();
                self.after_scroll(scrolled);
                self.active_mut().carriage_return();
            }
            (None, b'H') => self.active_mut().set_tab_stop(),
            (None, b'M') => self.active_mut().reverse_index(),
            (None, b'Z') => self.responses.extend_from_slice(b"\x1b[?6c"),
            (None, b'c') => self.reset(),
            (Some(b'#'), b'8') => self.alignment_test(),
            (Some(b'('), designator) => self.active_mut().designate_charset(0, designator),
            (Some(b')'), designator) => self.active_mut().designate_charset(1, designator),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if std::mem::take(&mut self.osc_truncated) {
            return;
        }
        self.flush_pending();
        let Some((kind, rest)) = params.split_first() else {
            return;
        };
        match *kind {
            b"0" | b"1" | b"2" => {
                let title = rest
                    .iter()
                    .map(|part| String::from_utf8_lossy(part))
                    .collect::<Vec<_>>()
                    .join(";");
                if *kind != b"2" {
                    self.icon_title = title.clone();
                }
                if *kind != b"1" {
                    self.title = title;
                }
            }
            b"7" => {
                // OSC 7 is `file://host/path`.
                if let Some(uri) = rest.first() {
                    self.cwd = Some(String::from_utf8_lossy(uri).into_owned());
                }
            }
            b"8" => {
                // OSC 8 ; params ; URI: empty URI closes the current link.
                let params = rest.first().copied().unwrap_or(b"");
                let uri = rest.get(1..).unwrap_or(&[]).join(&b';');
                if uri.is_empty() || uri.len() > MAX_HYPERLINK_URI {
                    self.active_mut().pen_mut().link = None;
                    return;
                }
                let id = hyperlink_id(params);
                let link = Rc::new(Hyperlink::new(
                    String::from_utf8_lossy(&uri).into_owned(),
                    id,
                ));
                self.active_mut().pen_mut().link = Some(link);
            }
            b"52" => {
                if let Some(target) = rest.first().and_then(|pc| ClipboardTarget::from_param(pc)) {
                    let payload = rest.get(1).copied().unwrap_or(b"");
                    if payload == b"?" {
                        self.push_clipboard_request(ClipboardRequest::Query { target });
                    } else if payload.len() <= MAX_CLIPBOARD_BASE64
                        && let Some(data) = decode_base64(payload)
                        && data.len() <= MAX_CLIPBOARD_BYTES
                    {
                        self.push_clipboard_request(ClipboardRequest::Set { target, data });
                    }
                }
            }
            _ => {}
        }
    }

    // DCS payloads (e.g. sixel, DECRQSS) are consumed and ignored for now.
    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {
        self.flush_pending();
    }

    fn put(&mut self, _byte: u8) {}

    fn unhook(&mut self) {
        self.flush_pending();
    }
}

/// Applies the `38`/`48` extended color forms; returns how many parameters
/// were consumed. Accepts both `5;n` / `2;r;g;b` and the colon forms.
fn apply_extended_color(params: &[u16], target: &mut Color) -> usize {
    match params.first() {
        Some(5) => {
            if let Some(&index) = params.get(1) {
                *target = Color::Indexed(u8::try_from(index).unwrap_or(u8::MAX));
                2
            } else {
                0
            }
        }
        Some(2) => {
            // Colon form may include an empty colorspace slot: 2::r:g:b.
            let rgb = if params.len() >= 5 {
                params.get(2..=4)
            } else {
                params.get(1..=3)
            };
            if let Some(&[r, g, b]) = rgb.and_then(|slice| <&[u16; 3]>::try_from(slice).ok()) {
                *target = Color::Rgb(component(r), component(g), component(b));
                4
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn component(value: u16) -> u8 {
    u8::try_from(value).unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::Terminal;
    use crate::Cell;

    fn run(input: &str, cols: u16, rows: u16) -> String {
        let mut terminal = Terminal::new(cols, rows, 100);
        terminal.advance(input.as_bytes());
        terminal.screen().dump()
    }

    #[test]
    fn damage_covers_every_changed_cell() {
        let sequences: &[&[u8]] = &[
            b"hello",
            b"\r\nworld",
            b"\x1b[2J",
            b"\x1b[1;2H\x1b[K",
            b"\x1b[2@",
            b"\x1b[2P",
            b"\x1b[L",
            b"\x1b[M",
            b"abcdefghij",
            b"\x1b[?1049h\x1b[2;2Halt",
            b"\x1b[?1049l",
            b"a\x1b[2;3H\x1b[?25l\x1b[?25h",
            b"\x1b[2;4r\x1b[4;1H\n",
            b"\x1b#8",
            b"\x08\x09",
            b"\x1b[3;3H\x1b[2J",
            "e\u{0301}".as_bytes(),
            b"\x1b[2;1H\x1b[1P\x1b[1@",
        ];
        let mut terminal = Terminal::new(10, 5, 100);
        for sequence in sequences {
            terminal.clear_damage();
            let before: Vec<Vec<Cell>> = (0..terminal.screen().rows())
                .map(|row| {
                    (0..terminal.screen().cols())
                        .map(|col| terminal.screen().cell(row, col).clone())
                        .collect()
                })
                .collect();
            terminal.advance(sequence);
            let screen = terminal.screen();
            let damage = screen.damage();
            for row in 0..screen.rows() {
                let changed = (0..screen.cols()).any(|col| {
                    let old = &before[usize::from(row)][usize::from(col)];
                    screen.cell(row, col) != old
                });
                assert!(
                    !changed || damage.includes(row),
                    "row {row} changed by {sequence:?} but was not marked damaged"
                );
            }
            terminal.clear_damage();
            assert!(terminal.screen().damage().is_empty());
        }
    }

    #[test]
    fn title_and_cwd_from_osc() {
        let mut terminal = Terminal::new(10, 2, 10);
        terminal.advance(b"\x1b]0;my title\x07\x1b]7;file://host/tmp\x07");
        assert_eq!(terminal.title(), "my title");
        assert_eq!(terminal.icon_title(), "my title");
        assert_eq!(terminal.cwd(), Some("file://host/tmp"));
    }

    #[test]
    fn osc_split_across_chunks_and_st_terminator_work() {
        let mut terminal = Terminal::new(10, 2, 10);
        terminal.advance(b"\x1b");
        terminal.advance(b"]0;split title\x1b");
        assert_eq!(terminal.title(), "split title");
        terminal.advance(b"\\");
        terminal.advance(b"tail");
        assert_eq!(terminal.title(), "split title");
        assert!(terminal.screen().dump().contains("tail"));
        terminal.advance(b"\x1b]7;file://host/tmp\x07");
        assert_eq!(terminal.cwd(), Some("file://host/tmp"));
    }

    #[test]
    fn unterminated_oversized_osc_is_bounded() {
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance(b"\x1b]0;");
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..32 {
            terminal.advance(&chunk);
        }
        assert_eq!(terminal.title(), "");
        terminal.advance(b"\x07");
        assert_eq!(terminal.title(), "");
        terminal.advance(b"\x1b]0;after\x07");
        assert_eq!(terminal.title(), "after");
    }

    #[test]
    fn oversized_osc_52_is_dropped_not_truncated() {
        let mut terminal = Terminal::new(10, 2, 0);
        let mut stream = Vec::new();
        stream.extend_from_slice(b"\x1b]52;cccccccccccc;");
        let payload =
            crate::clipboard::encode_base64(&vec![b'x'; crate::clipboard::MAX_CLIPBOARD_BYTES]);
        assert_eq!(payload.len(), crate::clipboard::MAX_CLIPBOARD_BASE64);
        stream.extend_from_slice(payload.as_bytes());
        stream.push(b'A');
        stream.push(0x07);
        terminal.advance(&stream);
        assert_eq!(terminal.clipboard_requests(), []);
        terminal.advance(b"\x1b]2;ok\x07");
        assert_eq!(terminal.title(), "ok");
    }

    #[test]
    fn cursor_position_report_queues_a_response() {
        let mut terminal = Terminal::new(10, 5, 0);
        terminal.advance(b"\x1b[3;4H\x1b[6n");
        assert_eq!(terminal.responses(), b"\x1b[3;4R");
        terminal.clear_responses();
        assert_eq!(terminal.responses(), b"");
    }

    #[test]
    fn window_size_reports_queue_responses() {
        let mut terminal = Terminal::new(80, 24, 0);
        terminal.advance(b"\x1b[18t");
        assert_eq!(terminal.responses(), b"\x1b[8;24;80t");
        terminal.clear_responses();
        terminal.advance(b"\x1b[19t");
        assert_eq!(terminal.responses(), b"\x1b[9;24;80t");
        terminal.clear_responses();
        terminal.resize(100, 30);
        terminal.advance(b"\x1b[18t");
        assert_eq!(terminal.responses(), b"\x1b[8;30;100t");
    }

    #[test]
    fn window_title_report_queues_osc_response() {
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance(b"\x1b]2;hello\x07\x1b[21t");
        assert_eq!(terminal.responses(), b"\x1b]lhello\x1b\\");
        terminal.clear_responses();
        terminal.advance(b"\x1b]1;icon\x07\x1b[20t");
        assert_eq!(terminal.responses(), b"\x1b]Licon\x1b\\");
        terminal.clear_responses();
        terminal.advance(b"\x1bc\x1b[21t");
        assert_eq!(terminal.responses(), b"\x1b]l\x1b\\");
    }

    #[test]
    fn title_stack_push_and_pop() {
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance(b"\x1b]0;both\x07\x1b[22;0t\x1b]2;w\x07\x1b]1;i\x07\x1b[23;0t");
        assert_eq!(terminal.title(), "both");
        assert_eq!(terminal.icon_title(), "both");
        terminal.advance(b"\x1b]2;win\x07\x1b[22;2t\x1b]1;ic\x07\x1b[22;1t\x1b[23;0t");
        assert_eq!(terminal.title(), "win");
        assert_eq!(terminal.icon_title(), "ic");
    }

    #[test]
    fn soft_reset_restores_defaults_without_moving_cursor() {
        let mut terminal = Terminal::new(20, 10, 0);
        terminal.advance(b"\x1b[3;4H\x1b[2;5r\x1b[?6h\x1b[1;31m\x1b[5;6H\x1b[!p");
        assert_eq!(terminal.active().scroll_region(), (0, 9));
        let cursor = terminal.active().cursor();
        assert_eq!((cursor.row, cursor.col), (4, 5));
        terminal.advance(b"\x1b[6n");
        assert_eq!(terminal.responses(), b"\x1b[5;6R");
    }

    #[test]
    fn origin_mode_reports_relative_cursor_position() {
        let mut terminal = Terminal::new(20, 12, 0);
        terminal.advance(b"\x1b[6;11r\x1b[?6h\x1b[2;3H\x1b[6n");
        assert_eq!(terminal.responses(), b"\x1b[2;3R");
        terminal.clear_responses();
        terminal.advance(b"\x1b[99;99H\x1b[6n");
        assert_eq!(terminal.responses(), b"\x1b[6;20R");
    }

    #[test]
    fn rectangle_checksum_reports_cell_sum() {
        let mut terminal = Terminal::new(20, 5, 0);
        terminal.advance(b"\x1b[2;3Hhello\x1b[1;1H\x1bP0!~0065\x1b\\\x1b[1;1H");
        terminal.clear_responses();
        // Cell (row 2, col 3) is 'h' (0x68); a 1x1 rectangle reports it.
        terminal.advance(b"\x1b[7;;2;3;2;3*y");
        assert_eq!(terminal.responses(), b"\x1bP7!~0068\x1b\\");
        terminal.clear_responses();
        // A blank cell reports a space (0x20).
        terminal.advance(b"\x1b[9;;1;1;1;1*y");
        assert_eq!(terminal.responses(), b"\x1bP9!~0020\x1b\\");
    }

    #[test]
    fn grapheme_clusters_take_the_right_cells() {
        let mut terminal = Terminal::new(30, 2, 0);
        terminal.advance("👨‍👩‍👧A🇺🇸B👍🏽C❤️D❤E".as_bytes());
        let screen = terminal.screen();
        // Family ZWJ sequence: one two-column cell.
        assert_eq!(screen.cell(0, 0).text(), "👨‍👩‍👧");
        assert_eq!(screen.cell(0, 0).width, 2);
        assert!(screen.cell(0, 1).wide_tail);
        assert_eq!(screen.cell(0, 2).ch, 'A');
        // Regional-indicator flag pair: one two-column cell.
        assert_eq!(screen.cell(0, 3).text(), "🇺🇸");
        assert_eq!(screen.cell(0, 3).width, 2);
        assert!(screen.cell(0, 4).wide_tail);
        assert_eq!(screen.cell(0, 5).ch, 'B');
        // Emoji with a skin-tone modifier: one two-column cell.
        assert_eq!(screen.cell(0, 6).text(), "👍🏽");
        assert_eq!(screen.cell(0, 6).width, 2);
        assert!(screen.cell(0, 7).wide_tail);
        assert_eq!(screen.cell(0, 8).ch, 'C');
        // Heart + emoji presentation selector widens to two columns...
        assert_eq!(screen.cell(0, 9).text(), "❤️");
        assert_eq!(screen.cell(0, 9).width, 2);
        assert!(screen.cell(0, 10).wide_tail);
        assert_eq!(screen.cell(0, 11).ch, 'D');
        // ...while a bare heart stays one column.
        assert_eq!(screen.cell(0, 12).ch, '❤');
        assert_eq!(screen.cell(0, 12).width, 1);
        assert_eq!(screen.cell(0, 13).ch, 'E');
        assert_eq!(screen.cursor().col, 14);

        // A combining mark extends the previous cell instead of a new one.
        let mut terminal = Terminal::new(30, 1, 0);
        terminal.advance("e\u{301}x".as_bytes());
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).text(), "e\u{301}");
        assert_eq!(screen.cell(0, 0).width, 1);
        assert_eq!(screen.cell(0, 1).ch, 'x');
    }

    #[test]
    fn grapheme_clusters_join_across_reads() {
        // ZWJ family split across three reads.
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance("👨".as_bytes());
        terminal.advance("\u{200D}".as_bytes());
        terminal.advance("👩".as_bytes());
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).text(), "👨\u{200D}👩");
        assert_eq!(screen.cell(0, 0).width, 2);
        assert!(screen.cell(0, 1).wide_tail);
        assert_eq!(screen.cursor().col, 2);

        // Flag split between its two regional indicators; the second read
        // widens the previous cell if its lone width was one column.
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance("🇺".as_bytes());
        terminal.advance("🇸".as_bytes());
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).text(), "🇺🇸");
        assert_eq!(screen.cell(0, 0).width, 2);
        assert!(screen.cell(0, 1).wide_tail);
        assert_eq!(screen.cursor().col, 2);

        // Variation selector in a later read widens a lone heart.
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance("❤".as_bytes());
        terminal.advance("\u{FE0F}".as_bytes());
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).text(), "❤\u{FE0F}");
        assert_eq!(screen.cell(0, 0).width, 2);
        assert!(screen.cell(0, 1).wide_tail);
        assert_eq!(screen.cursor().col, 2);

        // A combining mark split from its base attaches to the previous cell.
        let mut terminal = Terminal::new(10, 1, 0);
        terminal.advance("e".as_bytes());
        terminal.advance("\u{301}".as_bytes());
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 0).text(), "e\u{301}");
        assert_eq!(screen.cursor().col, 1);
    }

    #[test]
    fn combining_mark_after_last_column_attaches_to_it() {
        let mut terminal = Terminal::new(4, 1, 0);
        terminal.advance("abcd\u{301}".as_bytes());
        let screen = terminal.screen();
        assert_eq!(screen.cell(0, 3).text(), "d\u{301}");
        assert_eq!(screen.cursor().col, 3);
    }

    #[test]
    fn combining_marks_stay_bounded() {
        let mut terminal = Terminal::new(4, 1, 0);
        terminal.advance("e".as_bytes());
        for _ in 0..100 {
            terminal.advance("\u{301}".as_bytes());
        }
        let cell = terminal.screen().cell(0, 0);
        assert_eq!(
            cell.extra.as_ref().map_or(0, |extra| extra.len()),
            crate::cell::MAX_EXTRA_BYTES
        );
        assert_eq!(cell.text().len(), "e".len() + crate::cell::MAX_EXTRA_BYTES);
    }

    #[test]
    fn sgr_sets_colors_and_attrs() {
        let mut terminal = Terminal::new(10, 2, 0);
        terminal.advance(b"\x1b[1;4;31;46mX");
        let cell = terminal.screen().cell(0, 0);
        assert_eq!(cell.ch, 'X');
        assert!(cell.attrs.bold);
        assert_eq!(cell.attrs.underline, crate::Underline::Single);
        assert_eq!(cell.fg, crate::Color::Indexed(1));
        assert_eq!(cell.bg, crate::Color::Indexed(6));
    }

    #[test]
    fn sgr_underline_styles() {
        use crate::Underline;
        let mut terminal = Terminal::new(20, 2, 0);
        terminal.advance(b"\x1b[4:2mA\x1b[4:3mB\x1b[4:4mC\x1b[4:5mD\x1b[4:0mE\x1b[4mF\x1b[24mG");
        let styles: Vec<Underline> = (0..7)
            .map(|col| terminal.screen().cell(0, col).attrs.underline)
            .collect();
        assert_eq!(
            styles,
            vec![
                Underline::Double,
                Underline::Curly,
                Underline::Dotted,
                Underline::Dashed,
                Underline::None,
                Underline::Single,
                Underline::None,
            ]
        );
    }

    #[test]
    fn truecolor_and_256_palette() {
        let mut terminal = Terminal::new(10, 1, 0);
        terminal.advance(b"\x1b[38;5;200;48;2;10;20;30mX");
        let cell = terminal.screen().cell(0, 0);
        assert_eq!(cell.fg, crate::Color::Indexed(200));
        assert_eq!(cell.bg, crate::Color::Rgb(10, 20, 30));
    }

    #[test]
    fn alternate_screen_roundtrip() {
        let mut terminal = Terminal::new(10, 2, 10);
        terminal.advance(b"main");
        terminal.advance(b"\x1b[?1049h");
        terminal.advance(b"alt");
        assert_eq!(run_cursor_row(&terminal), 0);
        terminal.advance(b"\x1b[?1049l");
        let dump = terminal.screen().dump();
        assert!(dump.starts_with("main"), "screen restored: {dump}");
    }

    #[test]
    fn focus_reporting_1004_toggles_and_survives_screen_switches() {
        let mut terminal = Terminal::new(10, 2, 10);
        assert!(!terminal.screen().modes().focus_events);
        terminal.advance(b"\x1b[?1004h");
        assert!(terminal.screen().modes().focus_events);
        terminal.advance(b"\x1b[?1049h");
        assert!(terminal.screen().modes().focus_events);
        terminal.advance(b"\x1b[?1004l");
        assert!(!terminal.screen().modes().focus_events);
        terminal.advance(b"\x1b[?1049l");
        assert!(!terminal.screen().modes().focus_events);
        terminal.advance(b"\x1b[?1004h\x1bc");
        assert!(!terminal.screen().modes().focus_events);
    }

    fn run_cursor_row(terminal: &Terminal) -> u16 {
        terminal.screen().cursor().row
    }

    #[test]
    fn erase_and_editing_sequences() {
        assert_eq!(run("abc\rXYZ", 5, 2), "XYZ\n\ncursor: 0;3\n");
        assert_eq!(run("abcdef\x1b[1;3H\x1b[K", 6, 2), "ab\n\ncursor: 0;2\n");
        assert_eq!(run("abcdef\x1b[1;3H\x1b[2P", 6, 2), "abef\n\ncursor: 0;2\n");
        assert_eq!(
            run("abcdef\x1b[1;3H\x1b[2@", 6, 2),
            "ab  cd\n\ncursor: 0;2\n"
        );
    }

    #[test]
    fn scroll_region_keeps_lines_in_place() {
        // Region rows 2-3 of a 4-row screen; LF at the bottom scrolls only it,
        // so "d" on row 4 stays put.
        let dump = run("a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[3;1H\n", 3, 4);
        assert_eq!(dump, "a\nc\n\nd\ncursor: 2;0\n");
    }

    #[test]
    fn dec_identification_and_1048_cursor_restore() {
        let mut terminal = Terminal::new(10, 3, 0);
        terminal.advance(b"\x1bZ");
        assert_eq!(terminal.responses(), b"\x1b[?6c");
        terminal.clear_responses();
        terminal.advance(b"\x1b[2;3H\x1b[?1048h\x1b[1;1H\x1b[?1048l");
        assert_eq!(terminal.screen().cursor().row, 1);
        assert_eq!(terminal.screen().cursor().col, 2);
    }

    #[test]
    fn scrollback_collects_lines_that_left_the_screen() {
        let mut terminal = Terminal::new(4, 2, 10);
        // "one" and "two" each get pushed when "three" wraps past the bottom.
        terminal.advance(b"one\r\ntwo\r\nthree");
        assert_eq!(terminal.scrollback().len(), 2);
        let line: String = terminal
            .scrollback()
            .line(0)
            .unwrap()
            .cells
            .iter()
            .map(|cell| cell.ch)
            .collect();
        assert_eq!(line, "one ");
    }
}
