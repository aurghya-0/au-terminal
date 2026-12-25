//! Property tests: arbitrary input must never panic and must leave the
//! screen in a consistent state.

use au_core::Terminal;
use proptest::prelude::*;

fn arbitrary_input() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..4096)
}

proptest! {
    #[test]
    fn arbitrary_bytes_never_panic(data in arbitrary_input()) {
        let mut terminal = Terminal::new(20, 6, 100);
        terminal.advance(&data);
        let _ = terminal.screen().dump();
    }

    #[test]
    fn screen_stays_consistent(data in arbitrary_input(), sizes in proptest::collection::vec((1u16..40, 1u16..10), 0..8)) {
        let mut terminal = Terminal::new(12, 4, 50);
        terminal.advance(&data);
        for (cols, rows) in sizes {
            terminal.resize(cols, rows);
        }
        let screen = terminal.screen();

        let cursor = screen.cursor();
        prop_assert!(cursor.row < screen.rows());
        prop_assert!(cursor.col < screen.cols());

        for row in 0..screen.rows() {
            for col in 0..screen.cols() {
                let cell = screen.cell(row, col);
                if cell.wide_tail {
                    prop_assert!(col > 0);
                    let lead = screen.cell(row, col - 1);
                    prop_assert!(!lead.wide_tail);
                    prop_assert_eq!(lead.width, 2);
                } else if cell.width == 2 {
                    prop_assert!(col + 1 < screen.cols());
                    prop_assert!(screen.cell(row, col + 1).wide_tail);
                }
            }
        }

        prop_assert!(terminal.scrollback().len() <= terminal.scrollback().limit());
    }

    #[test]
    fn selection_and_viewport_never_panic(
        data in arbitrary_input(),
        ops in proptest::collection::vec((0u8..3, 0u16..8, 0u16..40), 0..12),
    ) {
        let mut terminal = Terminal::new(20, 6, 50);
        terminal.advance(&data);
        terminal.scroll_view_up(5);
        for (kind, row, col) in ops {
            match kind {
                0 => { terminal.selection_start(row, col); }
                1 => { terminal.selection_word(row, col); }
                _ => { terminal.selection_line(row, col); }
            }
            terminal.selection_extend(row, col);
            let view = terminal.viewport();
            let _ = view.cell(row, col);
            let _ = view.selection_span(row);
            let _ = view.hyperlink(row, col);
            let _ = terminal.selection_text();
        }
        terminal.scroll_view_down(100);
        terminal.clear_selection();
        let _ = terminal.selection_text();
    }
}
