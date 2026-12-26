//! Golden fixture tests: every `.vtt` file under `tests/fixtures` is fed to a
//! fresh terminal and the resulting screen dump is snapshotted with insta.
//!
//! A fixture may begin with a directive line consumed by the harness:
//!
//! ```text
//! #! size=80x24 scrollback=1000
//! ```
//!
//! The rest of the file is terminal input written as text with these
//! escapes: `\xNN` (hex byte), `\e` (ESC), `\r`, `\n`, `\t`, `\\` and
//! `\R{cols}x{rows}` (a terminal resize at that point in the stream).
//! Everything else is fed as UTF-8, and one trailing newline at the end of
//! the file is ignored (write `\n` to feed a literal LF). Regenerate
//! snapshots after an intentional behavior change with:
//!
//! ```sh
//! INSTA_UPDATE=always cargo test -p au-core
//! ```

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use au_core::Terminal;

/// Parses `#! size=COLSxROWS scrollback=N` with sensible defaults.
fn parse_directive(line: &str) -> (u16, u16, usize) {
    let mut cols = 80;
    let mut rows = 24;
    let mut scrollback = 1000;
    for part in line.trim_start_matches("#!").split_whitespace() {
        if let Some(value) = part.strip_prefix("size=") {
            if let Some((c, r)) = value.split_once('x') {
                cols = c.parse().expect("fixture cols");
                rows = r.parse().expect("fixture rows");
            }
        } else if let Some(value) = part.strip_prefix("scrollback=") {
            scrollback = value.parse().expect("fixture scrollback");
        }
    }
    (cols, rows, scrollback)
}

/// One decoded piece of fixture input.
enum Input {
    Bytes(Vec<u8>),
    Resize(u16, u16),
}

/// Decodes the textual escape notation into terminal operations.
fn decode(input: &str) -> Vec<Input> {
    let mut out = Vec::new();
    let mut bytes = Vec::new();
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                bytes.push(u8::from_str_radix(&hex, 16).expect("valid \\xNN escape"));
            }
            Some('e') => bytes.push(0x1b),
            Some('r') => bytes.push(b'\r'),
            Some('n') => bytes.push(b'\n'),
            Some('t') => bytes.push(b'\t'),
            Some('R') => {
                let spec: String = chars
                    .by_ref()
                    .take_while(|ch| ch.is_ascii_digit() || *ch == 'x')
                    .collect();
                let (cols, rows) = spec.split_once('x').expect("\\R{cols}x{rows}");
                if !bytes.is_empty() {
                    out.push(Input::Bytes(std::mem::take(&mut bytes)));
                }
                out.push(Input::Resize(
                    cols.parse().expect("resize cols"),
                    rows.parse().expect("resize rows"),
                ));
            }
            Some('\\') | None => bytes.push(b'\\'),
            Some(other) => {
                bytes.push(b'\\');
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    if !bytes.is_empty() {
        out.push(Input::Bytes(bytes));
    }
    out
}

#[test]
fn fixtures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut paths: Vec<_> = fs::read_dir(&dir)
        .expect("tests/fixtures must exist")
        .map(|entry| entry.expect("readable dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "vtt"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no .vtt fixtures in {dir:?}");

    for path in paths {
        // Normalize Windows checkout line endings so fixtures are portable.
        let source = fs::read_to_string(&path)
            .expect("fixture is UTF-8 text")
            .replace("\r\n", "\n");
        let (input, cols, rows, scrollback) = match source.split_once('\n') {
            Some((header, rest)) if header.starts_with("#!") => {
                let (cols, rows, scrollback) = parse_directive(header);
                (rest, cols, rows, scrollback)
            }
            _ => (source.as_str(), 80, 24, 1000),
        };

        let mut terminal = Terminal::new(cols, rows, scrollback);
        // Text files end with a newline; it is not part of the input.
        let input = input.strip_suffix('\n').unwrap_or(input);
        for item in decode(input) {
            match item {
                Input::Bytes(bytes) => terminal.advance(&bytes),
                Input::Resize(cols, rows) => terminal.resize(cols, rows),
            }
        }

        let mut dump = terminal.screen().dump();
        let _ = writeln!(dump, "scrollback: {}", terminal.scrollback().len());

        let name = path
            .file_stem()
            .expect("fixture has a stem")
            .to_string_lossy()
            .replace('.', "-");
        insta::assert_snapshot!(name, dump);
    }
}
