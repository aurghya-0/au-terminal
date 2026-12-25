//! Fuzzes `au-core`'s VT parser and terminal state machine.
//!
//! The terminal must accept arbitrary bytes without panicking and keep its
//! buffers bounded. Dimensions, scrollback and input chunking vary with the
//! fuzzer input so split escape sequences and tiny grids are exercised too.

#![no_main]

use au_core::Terminal;
use libfuzzer_sys::fuzz_target;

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

    // The parser must never exceed the configured scrollback or leave the
    // cursor outside the active screen.
    assert!(terminal.scrollback().len() <= scrollback);
    let cursor = terminal.screen().cursor();
    assert!(cursor.row < terminal.screen().rows());
    assert!(cursor.col < terminal.screen().cols());

    // Read-only snapshots must stay total for every state the parser reaches.
    let viewport = terminal.viewport();
    let _ = viewport.cell(0, 0);
    let _ = viewport.selection_span(0);
    let _ = terminal.screen().dump();
    let _ = terminal.selection_text();
});
