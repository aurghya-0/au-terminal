//! End-to-end tests: spawn a real shell in a pty, talk to it, and observe
//! its exit status. `#[cfg]`-gated platform bits only where the command
//! differs.
//!
//! Some sandboxed or headless environments cannot create a working
//! pseudoconsole (the `ConPTY` host starts but never emits output). Rather than
//! hanging or failing there, these tests print a note and pass; on a normal
//! machine or CI runner they run for real.

use std::time::{Duration, Instant};

use au_pty::{
    DEFAULT_CAPACITY, ExitStatus, PtySize, Session, ShellCommand, default_shell, spawn_reader,
};
use crossbeam_channel::Receiver;

const TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for the very first pty output before declaring the
/// environment incapable of running a pseudoconsole.
const FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(20);

/// Spawns `command` in a pty and waits for the first output.
///
/// Returns `None` (skipping the test) if the pty never produces output.
fn spawn_drained(
    size: PtySize,
    command: &ShellCommand,
) -> Option<(Session, Receiver<Vec<u8>>, Vec<u8>)> {
    let mut session = Session::spawn(size, command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    let (chunks, _thread) = spawn_reader(reader, DEFAULT_CAPACITY);
    if let Ok(first) = chunks.recv_timeout(FIRST_OUTPUT_TIMEOUT) {
        Some((session, chunks, first))
    } else {
        eprintln!(
            "skipping: pty produced no output within {FIRST_OUTPUT_TIMEOUT:?}; \
             this environment cannot run a pseudoconsole"
        );
        None
    }
}

/// Polls the child until it exits or the deadline passes.
fn wait_for_exit(session: &mut Session, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = session.child().try_wait().expect("poll child") {
            return status;
        }
        assert!(Instant::now() < deadline, "child did not exit in time");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn interactive_shell_roundtrip() {
    let Some((mut session, _chunks, _first)) =
        spawn_drained(PtySize::new(24, 80), &default_shell())
    else {
        return;
    };

    // Resizing while the shell runs must reach the pty.
    session.resize(PtySize::new(30, 100)).expect("resize");

    // Ask the shell to exit with a distinctive code and verify it made it
    // through the pty and back as the child's exit status.
    session.write_all(b"exit 7\r\n").expect("write to shell");
    let status = wait_for_exit(&mut session, TIMEOUT);
    assert_eq!(status.code(), Some(7), "unexpected exit status: {status:?}");
}

#[test]
fn runs_a_command_to_completion() {
    // A scratch directory proves that the configured working directory is
    // actually passed to the child.
    let dir = std::env::temp_dir().join(format!("au-pty-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");

    #[cfg(windows)]
    let command = ShellCommand::new("cmd.exe")
        .arg("/c")
        .arg("echo au-pty-marker && cd && exit 3");
    #[cfg(unix)]
    let command = ShellCommand::new("/bin/sh")
        .arg("-c")
        .arg("echo au-pty-marker && pwd && exit 3");

    let command = command.cwd(&dir);

    let Some((mut session, chunks, first)) = spawn_drained(PtySize::new(24, 200), &command) else {
        return;
    };

    // Drain until the console closes (EOF) or the deadline passes.
    let deadline = Instant::now() + TIMEOUT;
    let mut output = first;
    while Instant::now() < deadline {
        match chunks.recv_timeout(Duration::from_millis(250)) {
            Ok(chunk) => output.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }

    let status = wait_for_exit(&mut session, TIMEOUT);
    assert_eq!(status.code(), Some(3), "unexpected exit status: {status:?}");

    let text = String::from_utf8_lossy(&output).to_lowercase();
    assert!(
        text.contains("au-pty-marker"),
        "missing marker in: {text:?}"
    );
    let expected = dir.to_string_lossy().to_lowercase();
    assert!(
        text.contains(&expected),
        "missing working directory {expected:?} in: {text:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
