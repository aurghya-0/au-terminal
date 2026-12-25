//! End-to-end `ConPTY` edge cases: resizing while a child is on the alternate
//! screen. Gated to Windows and skipped when the environment cannot start a
//! pseudoconsole (like the `au-pty` shell tests).

#![cfg(windows)]

use std::time::{Duration, Instant};

use au_core::Terminal;
use au_pty::{DEFAULT_CAPACITY, PtySize, Session, ShellCommand, spawn_reader};
use crossbeam_channel::{Receiver, RecvTimeoutError};

const TIMEOUT: Duration = Duration::from_secs(30);
const FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(20);

/// Waits up to `timeout` for one chunk, feeding it to the terminal. Returns
/// `false` once the output channel disconnects.
fn pump_one(
    chunks: &Receiver<Vec<u8>>,
    terminal: &mut Terminal,
    output: &mut Vec<u8>,
    timeout: Duration,
) -> bool {
    match chunks.recv_timeout(timeout) {
        Ok(chunk) => {
            output.extend_from_slice(&chunk);
            terminal.advance(&chunk);
            true
        }
        Err(RecvTimeoutError::Timeout) => true,
        Err(RecvTimeoutError::Disconnected) => false,
    }
}

#[test]
fn resize_during_alternate_screen_is_consistent() {
    let script = r#"$e=[char]27; [Console]::Write("${e}[?1049h${e}[2J${e}[HALT-LINE"); Start-Sleep -Milliseconds 1200; [Console]::Write("${e}[5;1HEND=$([Console]::WindowWidth)x$([Console]::WindowHeight)"); Start-Sleep -Milliseconds 800; [Console]::Write("${e}[?1049l"); exit 0"#;
    let command = ShellCommand::new("powershell.exe")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(script);

    let mut terminal = Terminal::new(80, 24, 1000);
    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    let (chunks, _thread) = spawn_reader(reader, DEFAULT_CAPACITY);
    let mut output = Vec::new();
    let Ok(first) = chunks.recv_timeout(FIRST_OUTPUT_TIMEOUT) else {
        eprintln!(
            "skipping: pty produced no output within {FIRST_OUTPUT_TIMEOUT:?}; \
             this environment cannot run a pseudoconsole"
        );
        return;
    };
    output.extend_from_slice(&first);
    terminal.advance(&first);

    // Wait until the child's alternate-screen enter sequence took effect.
    let deadline = Instant::now() + TIMEOUT;
    while !terminal.is_alternate_screen() {
        assert!(
            Instant::now() < deadline,
            "alternate screen never became active; output: {:?}",
            String::from_utf8_lossy(&output)
        );
        if !pump_one(
            &chunks,
            &mut terminal,
            &mut output,
            Duration::from_millis(50),
        ) {
            break;
        }
    }
    assert!(
        terminal.is_alternate_screen(),
        "alternate screen never became active; output: {:?}",
        String::from_utf8_lossy(&output)
    );

    // Resize while the child is on the alternate screen.
    terminal.resize(100, 30);
    session
        .resize(PtySize::new(30, 100))
        .expect("resize during alternate screen");
    assert_eq!(
        (terminal.screen().cols(), terminal.screen().rows()),
        (100, 30)
    );

    let mut checked_alt = false;
    let mut status = None;
    let deadline = Instant::now() + TIMEOUT;
    while status.is_none() {
        if !pump_one(
            &chunks,
            &mut terminal,
            &mut output,
            Duration::from_millis(50),
        ) {
            break;
        }
        if !checked_alt && terminal.is_alternate_screen() {
            let dump = terminal.screen().dump();
            if dump.contains("END=100x30") {
                assert_eq!(dump.matches("ALT-LINE").count(), 1, "dump: {dump}");
                assert_eq!(dump.matches("END=100x30").count(), 1, "dump: {dump}");
                checked_alt = true;
            }
        }
        status = session.child().try_wait().expect("poll child");
        assert!(
            Instant::now() < deadline,
            "child did not exit after resize; output tail: {:?}",
            String::from_utf8_lossy(&output[output.len().saturating_sub(400)..])
        );
    }
    let status = status.expect("child exited");

    // Close the pseudoconsole and keep draining final output to EOF.
    drop(session);
    while let Ok(chunk) = chunks.recv_timeout(TIMEOUT) {
        output.extend_from_slice(&chunk);
        terminal.advance(&chunk);
    }

    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("END=100x30"),
        "child did not observe the new size; output: {text:?}"
    );
    assert!(
        checked_alt,
        "never observed the resized alternate screen with END=100x30"
    );
    assert_eq!(status.code(), Some(0), "unexpected exit status: {status:?}");
    assert!(!terminal.is_alternate_screen());
    assert_eq!(
        (terminal.screen().cols(), terminal.screen().rows()),
        (100, 30)
    );
    let dump = terminal.screen().dump();
    assert!(!dump.contains("ALT-LINE"), "alt content leaked: {dump}");
    assert!(!dump.contains("END=100x30"), "alt content leaked: {dump}");
}
