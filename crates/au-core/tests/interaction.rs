//! Interaction-core tests: scrollback viewport, selection, OSC 8 hyperlinks
//! and OSC 52 clipboard requests.

use au_core::{ClipboardRequest, ClipboardTarget, Position, SelectionKind, Terminal};

fn row_text(terminal: &Terminal, row: u16) -> String {
    let view = terminal.viewport();
    let mut out = String::new();
    for col in 0..view.cols() {
        let cell = view.cell(row, col);
        if !cell.wide_tail {
            out.push(cell.ch);
        }
    }
    out.trim_end().to_string()
}

#[test]
fn scrollback_view_shows_history_and_clamps() {
    let mut terminal = Terminal::new(6, 2, 10);
    terminal.advance(b"one\r\ntwo\r\nthree");
    assert_eq!(terminal.scrollback().len(), 1);
    assert_eq!(row_text(&terminal, 0), "two");
    assert_eq!(row_text(&terminal, 1), "three");

    terminal.clear_damage();
    assert!(terminal.scroll_view_up(1));
    assert_eq!(terminal.scroll_offset(), 1);
    assert_eq!(row_text(&terminal, 0), "one");
    assert_eq!(row_text(&terminal, 1), "two");
    assert!(
        terminal.viewport().cursor().is_none(),
        "cursor scrolls away"
    );
    assert!(terminal.screen().damage().is_full());

    // Clamped at the oldest history line.
    assert!(!terminal.scroll_view_up(5));
    assert_eq!(terminal.scroll_offset(), 1);
    assert!(terminal.scroll_view_down(1));
    assert_eq!(terminal.scroll_offset(), 0);
    assert_eq!(row_text(&terminal, 0), "two");
    assert_eq!(terminal.viewport().cursor().map(|c| c.row), Some(1));

    // Output snaps the view back to the live bottom.
    terminal.scroll_view_up(1);
    assert_eq!(terminal.scroll_offset(), 1);
    terminal.advance(b"!");
    assert_eq!(terminal.scroll_offset(), 0);

    // Top reaches the end of history; bottom returns to the live screen.
    terminal.advance(b"\r\nfour");
    terminal.advance(b"\r\nfive");
    assert_eq!(terminal.scrollback().len(), 3);
    assert!(terminal.scroll_to_top());
    assert_eq!(terminal.scroll_offset(), 3);
    assert_eq!(row_text(&terminal, 0), "one");
    assert_eq!(row_text(&terminal, 1), "two");
    assert!(terminal.scroll_to_bottom());
    assert_eq!(row_text(&terminal, 0), "four");
    assert_eq!(row_text(&terminal, 1), "five");
}

#[test]
fn alternate_screen_has_no_scrollback_view() {
    let mut terminal = Terminal::new(5, 2, 10);
    terminal.advance(b"one\r\ntwo\r\nthree");
    assert_eq!(terminal.scrollback().len(), 1);
    terminal.scroll_view_up(1);
    assert_eq!(terminal.scroll_offset(), 1);
    terminal.advance(b"\x1b[?1049h");
    assert!(terminal.is_alternate_screen());
    assert_eq!(terminal.scroll_offset(), 0);
    assert!(!terminal.scroll_view_up(1));
    assert_eq!(row_text(&terminal, 0), "");
    terminal.advance(b"alt");
    assert_eq!(row_text(&terminal, 0), "alt");
    terminal.advance(b"\x1b[?1049l");
    assert!(!terminal.is_alternate_screen());
    assert_eq!(terminal.scroll_offset(), 0);
}

#[test]
fn linear_selection_copies_rows_and_trims_spaces() {
    let mut terminal = Terminal::new(10, 3, 10);
    terminal.advance(b"hello\r\nworld\r\n!");
    terminal.clear_damage();
    assert!(terminal.selection_start(0, 1));
    assert!(terminal.selection_extend(1, 2));
    assert_eq!(
        terminal.selection().map(|s| s.kind()),
        Some(SelectionKind::Linear)
    );
    assert_eq!(
        terminal.selection(),
        Some(au_core::Selection::new(
            Position { row: 0, col: 1 },
            Position { row: 1, col: 2 },
            SelectionKind::Linear
        ))
    );
    assert_eq!(terminal.selection_text().as_deref(), Some("ello\nwor"));

    let view = terminal.viewport();
    assert_eq!(view.selection_span(0), Some((1, 9)));
    assert_eq!(view.selection_span(1), Some((0, 2)));
    assert_eq!(view.selection_span(2), None);

    // A selection change dirties the screen for the renderer.
    assert!(terminal.screen().damage().is_full());
    assert!(terminal.clear_selection());
    assert!(!terminal.clear_selection());
    assert_eq!(terminal.selection_text(), None);
}

#[test]
fn selection_is_normalized_when_dragged_backwards() {
    let mut terminal = Terminal::new(10, 2, 0);
    terminal.advance(b"abc\r\ndef");
    terminal.selection_start(1, 1);
    terminal.selection_extend(0, 1);
    assert_eq!(terminal.selection_text().as_deref(), Some("bc\nde"));
}

#[test]
fn selection_widens_to_include_whole_wide_glyphs() {
    let mut terminal = Terminal::new(8, 2, 0);
    terminal.advance("a宽b".as_bytes());
    // Selecting the tail half selects the whole wide character.
    terminal.selection_start(0, 2);
    assert_eq!(terminal.selection_text().as_deref(), Some("宽"));
    // Selecting the lead half does too.
    terminal.selection_start(0, 1);
    terminal.selection_extend(0, 1);
    assert_eq!(terminal.selection_text().as_deref(), Some("宽"));
    assert_eq!(terminal.viewport().selection_span(0), Some((1, 2)));
    // Selecting around it keeps the glyph intact.
    terminal.selection_start(0, 0);
    terminal.selection_extend(0, 3);
    assert_eq!(terminal.selection_text().as_deref(), Some("a宽b"));
}

#[test]
fn word_selection_selects_whole_words_and_urls() {
    let mut terminal = Terminal::new(30, 1, 0);
    terminal.advance(b"see https://example.com/x now");
    terminal.selection_word(0, 10);
    assert_eq!(
        terminal.selection().map(|s| s.kind()),
        Some(SelectionKind::Word)
    );
    assert_eq!(
        terminal.selection_text().as_deref(),
        Some("https://example.com/x")
    );
    // Dragging word-wise from the URL to the last word spans the gap.
    terminal.selection_extend(0, 27);
    assert_eq!(
        terminal.selection_text().as_deref(),
        Some("https://example.com/x now")
    );
    // Dragging backwards expands toward the earlier word.
    terminal.selection_word(0, 27);
    terminal.selection_extend(0, 10);
    assert_eq!(
        terminal.selection_text().as_deref(),
        Some("https://example.com/x now")
    );
    terminal.selection_word(0, 1);
    assert_eq!(terminal.selection_text().as_deref(), Some("see"));
}

#[test]
fn line_selection_selects_full_rows() {
    let mut terminal = Terminal::new(10, 3, 0);
    terminal.advance(b"first\r\nsecond   \r\nthird");
    terminal.selection_line(1, 2);
    assert_eq!(
        terminal.selection_text().as_deref(),
        Some("second"),
        "one line trims trailing blanks"
    );
    assert_eq!(terminal.viewport().selection_span(0), None);
    assert_eq!(terminal.viewport().selection_span(1), Some((0, 9)));
    terminal.selection_extend(2, 0);
    assert_eq!(terminal.selection_text().as_deref(), Some("second\nthird"));
}

#[test]
fn soft_wrapped_rows_join_without_newline_when_copied() {
    let mut terminal = Terminal::new(5, 2, 0);
    terminal.advance(b"abcdefgh");
    terminal.selection_start(0, 1);
    terminal.selection_extend(1, 1);
    assert_eq!(terminal.selection_text().as_deref(), Some("bcdefg"));
    // A hard line break between rows stays a newline.
    let mut hard = Terminal::new(5, 2, 0);
    hard.advance(b"abc\r\ndef");
    hard.selection_start(0, 0);
    hard.selection_extend(1, 1);
    assert_eq!(hard.selection_text().as_deref(), Some("abc\nde"));
}

#[test]
fn selection_uses_visible_rows_when_scrolled_back() {
    let mut terminal = Terminal::new(5, 2, 10);
    terminal.advance(b"one\r\ntwo\r\nthree");
    assert_eq!(terminal.scrollback().len(), 1);
    terminal.scroll_view_up(1);
    // Viewport row 0 is scrollback "one", row 1 is screen "two".
    terminal.selection_start(0, 0);
    terminal.selection_extend(1, 2);
    assert_eq!(terminal.selection_text().as_deref(), Some("one\ntwo"));
    // Scrolling back to the bottom keeps history-coordinate selection.
    terminal.scroll_view_down(1);
    assert_eq!(terminal.selection_text().as_deref(), Some("one\ntwo"));
    assert_eq!(terminal.viewport().selection_span(0), Some((0, 2)));
    assert_eq!(terminal.viewport().selection_span(1), None);
}

#[test]
fn selection_shifts_with_scrollback_eviction_or_clears() {
    let mut terminal = Terminal::new(4, 2, 2);
    terminal.advance(b"a\r\nb\r\nc\r\nd");
    assert_eq!(terminal.scrollback().len(), 2);
    terminal.scroll_view_up(2);
    assert_eq!(row_text(&terminal, 0), "a");
    assert_eq!(row_text(&terminal, 1), "b");

    // Select "b" (history row 1); evicting "a" shifts it to row 0.
    terminal.selection_start(1, 0);
    terminal.selection_extend(1, 0);
    assert_eq!(terminal.selection_text().as_deref(), Some("b"));
    terminal.advance(b"\r\n");
    assert_eq!(terminal.scrollback().len(), 2);
    assert_eq!(terminal.scroll_offset(), 0, "output snaps to the bottom");
    assert_eq!(
        terminal.selection().map(|s| s.origin().row),
        Some(0),
        "selection follows the line into the new scrollback"
    );
    assert_eq!(terminal.selection_text().as_deref(), Some("b"));

    // Selecting the oldest line and evicting it clears the selection.
    terminal.scroll_view_up(2);
    assert_eq!(row_text(&terminal, 0), "b");
    terminal.selection_start(0, 0);
    terminal.selection_extend(0, 0);
    terminal.advance(b"\r\n");
    assert_eq!(terminal.selection(), None);
    assert_eq!(terminal.selection_text(), None);
}

#[test]
fn resize_clears_selection_and_clamps_scroll() {
    let mut terminal = Terminal::new(8, 2, 2);
    terminal.advance(b"aaaa\r\nbbbb\r\ncccc");
    terminal.scroll_view_up(2);
    terminal.selection_start(0, 0);
    terminal.selection_extend(0, 1);
    terminal.resize(12, 3);
    assert_eq!(terminal.selection(), None);
    assert!(terminal.scroll_offset() <= terminal.scrollback().len());
}

#[test]
fn ed3_clears_selection_and_marks_screen_damaged() {
    let mut terminal = Terminal::new(10, 2, 10);
    terminal.advance(b"hello\r\nworld");
    terminal.selection_start(0, 0);
    terminal.selection_extend(1, 2);
    terminal.clear_damage();
    terminal.advance(b"\x1b[3J");
    assert_eq!(terminal.selection(), None);
    assert_eq!(terminal.scrollback().len(), 0);
    assert!(terminal.screen().damage().is_full());
}

#[test]
fn osc8_links_attach_to_cells_and_ignore_sgr_reset() {
    let mut terminal = Terminal::new(20, 2, 0);
    terminal.advance(b"\x1b]8;id=doc;https://example.com/doc\x1b\\do");
    terminal.advance(b"c\x1b[0m");
    terminal.advance(b"s\x1b]8;;\x1b\\x");
    let screen = terminal.screen();
    for col in 0..4 {
        let link = screen.cell(0, col).hyperlink().expect("linked cell");
        assert_eq!(link.uri(), "https://example.com/doc");
        assert_eq!(link.id(), Some("doc"));
    }
    assert!(screen.cell(0, 4).hyperlink().is_none(), "closed link");
    assert_eq!(
        terminal
            .viewport()
            .hyperlink(0, 1)
            .map(au_core::Hyperlink::uri),
        Some("https://example.com/doc")
    );

    // A second OSC 8 without params works with BEL and replaces the link.
    terminal.advance(b"\x1b[2;1H\x1b]8;;https://example.org\x07z\x1b]8;;\x07");
    let link = terminal.screen().cell(1, 0).hyperlink().unwrap();
    assert_eq!(link.uri(), "https://example.org");
    assert_eq!(link.id(), None);
    assert!(terminal.screen().cell(1, 1).hyperlink().is_none());

    // Links survive reflow/resize with their cells.
    terminal.resize(10, 2);
    assert_eq!(
        terminal
            .screen()
            .cell(0, 0)
            .hyperlink()
            .map(au_core::Hyperlink::uri),
        Some("https://example.com/doc")
    );
}

#[test]
fn osc8_dump_reports_links_for_fixtures() {
    let mut terminal = Terminal::new(12, 1, 0);
    terminal.advance(b"\x1b]8;id=1;http://a\x07ab\x1b]8;;\x07c");
    let dump = terminal.screen().dump();
    assert!(dump.contains("0,0: link=http://a id=1"), "{dump}");
    assert!(dump.contains("0,1: link=http://a id=1"), "{dump}");
    assert!(!dump.contains("0,2: link="), "{dump}");
}

#[test]
fn osc52_set_query_invalid_and_limits() {
    let mut terminal = Terminal::new(10, 2, 0);
    terminal.advance(b"\x1b]52;c;aGVsbG8=\x07");
    assert_eq!(
        terminal.clipboard_requests(),
        &[ClipboardRequest::Set {
            target: ClipboardTarget::Clipboard,
            data: b"hello".to_vec(),
        }]
    );
    terminal.clear_clipboard_requests();
    assert_eq!(terminal.clipboard_requests(), []);

    terminal.advance(b"\x1b]52;p;?\x1b\\");
    assert_eq!(
        terminal.clipboard_requests(),
        &[ClipboardRequest::Query {
            target: ClipboardTarget::Primary,
        }]
    );
    terminal.clear_clipboard_requests();

    // Invalid base64 and unknown selection are ignored.
    terminal.advance(b"\x1b]52;c;***\x07\x1b]52;q;aGk=\x07");
    assert_eq!(terminal.clipboard_requests(), []);

    // Oversized payloads are dropped before decoding; memory stays bounded.
    let mut oversized = b"\x1b]52;c;".to_vec();
    oversized.extend(std::iter::repeat_n(b'A', 400_000));
    oversized.push(0x07);
    terminal.advance(&oversized);
    assert_eq!(terminal.clipboard_requests(), []);

    // A clipboard query answer encodes back into OSC 52 bytes.
    terminal.clear_responses();
    terminal.clipboard_response(ClipboardTarget::Clipboard, b"hi");
    assert_eq!(terminal.responses(), b"\x1b]52;c;aGk=\x1b\\");
    terminal.clear_responses();
    terminal.clipboard_response(ClipboardTarget::Primary, b"");
    assert_eq!(terminal.responses(), b"\x1b]52;p;\x1b\\");

    // Requests are capped; a flood cannot grow the queue without bound.
    let mut flood = Vec::new();
    for _ in 0..100 {
        flood.extend_from_slice(b"\x1b]52;c;aGk=\x07");
    }
    terminal.advance(&flood);
    assert_eq!(terminal.clipboard_requests().len(), 64);
}
