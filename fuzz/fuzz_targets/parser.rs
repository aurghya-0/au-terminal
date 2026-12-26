//! Fuzzes `au-core`'s VT parser and terminal state machine.
//!
//! The terminal must accept arbitrary bytes without panicking and keep its
//! buffers bounded. Dimensions, scrollback and input chunking vary with the
//! fuzzer input so split escape sequences and tiny grids are exercised too.

#![no_main]

use au_core::{MAX_EXTRA_BYTES, MAX_OSC_BYTES, Terminal};
use libfuzzer_sys::fuzz_target;

fn assert_bounded(terminal: &Terminal) {
    assert!(terminal.title().len() <= MAX_OSC_BYTES);
    assert!(terminal.icon_title().len() <= MAX_OSC_BYTES);
    assert!(terminal.cwd().is_none_or(|cwd| cwd.len() <= MAX_OSC_BYTES));
    let screen = terminal.screen();
    for row in 0..screen.rows() {
        for col in 0..screen.cols() {
            if let Some(extra) = &screen.cell(row, col).extra {
                assert!(extra.len() <= MAX_EXTRA_BYTES);
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        return;
    }
    let cols = 1 + u16::from(data[0] % 120);
    let rows = 1 + u16::from(data[1] % 40);
    let chunk_size = 1 + usize::from(data[2] % 128);
    let scrollback = usize::from(data[3]) * 32;
    let resized_cols = 1 + u16::from(data[data.len() - 1] % 120);
    let resized_rows = 1 + u16::from(data[data.len() - 2] % 40);

    let mut terminal = Terminal::new(cols, rows, scrollback);
    for (index, chunk) in data[4..].chunks(chunk_size).enumerate() {
        if index == 1 {
            terminal.resize(resized_cols, resized_rows);
        }
        terminal.advance(chunk);
        let _ = terminal.responses().len();
        let _ = terminal.title();
        let _ = terminal.cwd();
        terminal.clear_responses();
    }

    // Seed long unterminated OSC and combining-mark streams from tiny inputs
    // so growth bugs are reachable without a huge corpus entry.
    if let Some(selector) = data.get(4).copied() {
        match selector % 8 {
            0 => {
                let mut osc = b"\x1b]0;".to_vec();
                osc.resize(MAX_OSC_BYTES + 1024, b'A');
                terminal.advance(&osc);
                assert_bounded(&terminal);
                terminal.advance(b"\x07\x1b]2;after\x07");
            }
            1 => {
                let mut marks = String::from("e");
                for _ in 0..4096 {
                    marks.push('\u{301}');
                }
                terminal.advance(marks.as_bytes());
            }
            _ => {}
        }
    }

    // The parser must never exceed the configured scrollback or leave the
    // cursor outside the active screen, and buffered strings must stay bounded.
    assert!(terminal.scrollback().len() <= scrollback);
    let cursor = terminal.screen().cursor();
    assert!(cursor.row < terminal.screen().rows());
    assert!(cursor.col < terminal.screen().cols());
    assert_bounded(&terminal);

    // Read-only snapshots must stay total for every state the parser reaches.
    let viewport = terminal.viewport();
    let _ = viewport.cell(0, 0);
    let _ = viewport.selection_span(0);
    let _ = terminal.screen().dump();
    let _ = terminal.selection_text();
});
