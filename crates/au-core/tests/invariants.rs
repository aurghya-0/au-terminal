//! Property tests: arbitrary input must never panic and must leave the
//! screen in a consistent state.

use au_core::Terminal;
use proptest::prelude::*;
use unicode_width::UnicodeWidthChar;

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
                    prop_assert_eq!(lead.ch.width(), Some(2));
                } else if cell.ch.width() == Some(2) {
                    prop_assert!(col + 1 < screen.cols());
                    prop_assert!(screen.cell(row, col + 1).wide_tail);
                }
            }
        }

        prop_assert!(terminal.scrollback().len() <= terminal.scrollback().limit());
    }
}
