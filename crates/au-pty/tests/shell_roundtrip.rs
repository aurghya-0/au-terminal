//! End-to-end tests: spawn a real shell in a pty, talk to it, and observe
//! its exit status. `#[cfg]`-gated platform bits only where the command
//! differs.
//!
//! Some sandboxed or headless environments cannot create a working
//! pseudoconsole (the `ConPTY` host starts but never emits output). Rather than
//! hanging or failing there, these tests print a note and pass; on a normal
//! machine or CI runner they run for real.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use au_pty::{
    DEFAULT_CAPACITY, ExitStatus, PtySize, Session, ShellCommand, default_shell, spawn_reader,
    spawn_reader_notifying,
};
use crossbeam_channel::{Receiver, RecvTimeoutError};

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

#[cfg(unix)]
#[test]
fn bare_program_name_is_resolved_before_fork() {
    let command = ShellCommand::new("sh")
        .arg("-c")
        .arg("printf au-resolved-marker");
    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    let (chunks, _thread) = spawn_reader(reader, DEFAULT_CAPACITY);
    let mut output = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        match chunks.recv_timeout(Duration::from_millis(250)) {
            Ok(chunk) => output.extend_from_slice(&chunk),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    let status = wait_for_exit(&mut session, TIMEOUT);
    assert!(status.success(), "unexpected exit status: {status:?}");
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("au-resolved-marker"),
        "bare PATH program produced: {text:?}"
    );
}

#[cfg(unix)]
#[test]
fn reaped_child_pid_is_cleared_before_session_drop() {
    let command = ShellCommand::new("/bin/sh").arg("-c").arg("exit 0");
    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let status = wait_for_exit(&mut session, TIMEOUT);
    assert!(status.success(), "unexpected exit status: {status:?}");
    let pid = session.child().pid();
    if pid == 0 {
        drop(session);
    } else {
        // Avoid exercising the buggy drop-time signal while this test fails.
        std::mem::forget(session);
    }
    assert_eq!(
        pid, 0,
        "a reaped child must clear its pid so drop cannot signal a reused process"
    );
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

    // Ask the shell to exit with a distinctive code through a cloned input
    // handle (the path the UI writer thread uses).
    let mut input = session.clone_input().expect("clone pty input");
    std::io::Write::write_all(&mut input, b"exit 7\r\n").expect("write to shell");
    std::io::Write::flush(&mut input).expect("flush pty input");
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

#[test]
fn exit_codes_are_reported() {
    #[cfg(windows)]
    let cases: &[(&str, i32)] = &[
        ("0", 0),
        ("1", 1),
        ("42", 42),
        ("255", 255),
        ("-1", -1),
        ("259", 259),
    ];
    // Unix exit codes are truncated to eight bits by the OS.
    #[cfg(unix)]
    let cases: &[(&str, i32)] = &[("0", 0), ("1", 1), ("42", 42), ("255", 255)];

    for &(code, expected) in cases {
        #[cfg(windows)]
        let command = ShellCommand::new("cmd.exe")
            .arg("/c")
            .arg(format!("echo exit-marker & exit /b {code}"));
        #[cfg(unix)]
        let command = ShellCommand::new("/bin/sh")
            .arg("-c")
            .arg(format!("echo exit-marker; exit {code}"));

        let Some((mut session, _chunks, _first)) = spawn_drained(PtySize::new(24, 80), &command)
        else {
            return;
        };
        let status = wait_for_exit(&mut session, TIMEOUT);
        assert_eq!(status.code(), Some(expected), "exit code for {code}");
    }
}

#[test]
fn final_output_survives_exit() {
    #[cfg(windows)]
    let command = ShellCommand::new("cmd.exe")
        .arg("/c")
        .arg("echo start-marker & echo final-marker & exit /b 5");
    #[cfg(unix)]
    let command = ShellCommand::new("/bin/sh")
        .arg("-c")
        .arg("echo start-marker; echo final-marker; exit 5");

    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    let (chunks, _thread) = spawn_reader(reader, DEFAULT_CAPACITY);
    let Ok(mut output) = chunks.recv_timeout(FIRST_OUTPUT_TIMEOUT) else {
        eprintln!(
            "skipping: pty produced no output within {FIRST_OUTPUT_TIMEOUT:?}; \
             this environment cannot run a pseudoconsole"
        );
        return;
    };

    let status = wait_for_exit(&mut session, TIMEOUT);
    assert_eq!(status.code(), Some(5), "unexpected exit status: {status:?}");

    // Close the pty the way the app does after observing exit, keep the
    // receiver alive, and drain to EOF: the console host flushes what it
    // still has buffered before the reader thread sees end-of-file.
    drop(session);
    while let Ok(chunk) = chunks.recv_timeout(TIMEOUT) {
        output.extend_from_slice(&chunk);
    }

    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("final-marker"),
        "final output was lost: {text:?}"
    );
}

#[test]
fn dropping_a_session_under_a_redraw_storm_returns_promptly() {
    #[cfg(windows)]
    let command = ShellCommand::new("cmd.exe")
        .arg("/c")
        .arg("for /l %i in (1,1,20000) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
    #[cfg(unix)]
    let command = ShellCommand::new("/bin/sh")
        .arg("-c")
        .arg("yes xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");

    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    // Capacity one and never drained: the reader thread blocks on send and
    // the output pipe fills while the child keeps writing.
    let (chunks, _thread) = spawn_reader(reader, 1);
    thread::sleep(Duration::from_millis(400));

    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    thread::spawn(move || {
        drop(session);
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => eprintln!("session dropped in {:?}", started.elapsed()),
        Err(err) => panic!("dropping the session under a redraw storm hung: {err}"),
    }
    // Dropping the receiver lets the blocked reader thread exit.
    drop(chunks);
}

#[test]
fn redraw_storm_is_drained_with_bounded_backpressure() {
    const CAPACITY: usize = 4;

    let dir = std::env::temp_dir().join(format!("au-pty-storm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file = dir.join("storm.txt");
    let mut content = String::with_capacity(2 * 1024 * 1024);
    for line in 0..12_000 {
        let _ = writeln!(
            content,
            "line {line:05} xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        );
    }
    content.push_str("storm-final\r\n");
    std::fs::write(&file, content).expect("write storm file");

    #[cfg(windows)]
    let command = ShellCommand::new("cmd.exe")
        .arg("/c")
        .arg("type storm.txt & exit /b 9")
        .cwd(&dir);
    #[cfg(unix)]
    let command = ShellCommand::new("/bin/sh")
        .arg("-c")
        .arg("cat storm.txt; exit 9")
        .cwd(&dir);

    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    let (chunks, _thread) = spawn_reader(reader, CAPACITY);

    let mut output = Vec::new();
    let mut resized = false;
    let deadline = Instant::now() + TIMEOUT;
    let mut status = None;
    while Instant::now() < deadline {
        while let Ok(chunk) = chunks.try_recv() {
            output.extend_from_slice(&chunk);
            assert!(chunks.len() <= CAPACITY, "bounded channel overflow");
        }
        if !resized && !output.is_empty() {
            session
                .resize(PtySize::new(30, 100))
                .expect("resize mid-storm");
            resized = true;
        }
        if status.is_none() {
            status = session.child().try_wait().expect("poll child");
        }
        if status.is_some() {
            break;
        }
        match chunks.recv_timeout(Duration::from_millis(20)) {
            Ok(chunk) => output.extend_from_slice(&chunk),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                status = session.child().try_wait().expect("poll child");
                break;
            }
        }
    }
    let status = status.expect("storm child did not exit in time");
    drop(session);
    while let Ok(chunk) = chunks.recv_timeout(TIMEOUT) {
        output.extend_from_slice(&chunk);
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert!(resized, "storm produced no output to resize against");
    assert_eq!(status.code(), Some(9), "unexpected exit status: {status:?}");
    let text = String::from_utf8_lossy(&output);
    let text_lower = text.to_lowercase();
    assert!(
        text_lower.contains("storm-final"),
        "final storm output missing after {} bytes",
        output.len()
    );
}

#[test]
fn reader_notifies_after_eof_disconnect() {
    #[cfg(windows)]
    let command = ShellCommand::new("cmd.exe")
        .arg("/c")
        .arg("echo notify-marker & exit /b 0");
    #[cfg(unix)]
    let command = ShellCommand::new("/bin/sh")
        .arg("-c")
        .arg("echo notify-marker; exit 0");

    let mut session = Session::spawn(PtySize::new(24, 80), &command).expect("spawn in pty");
    let reader = session.take_reader().expect("reader was not taken yet");
    let notifications = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notifications);
    let (chunks, _thread) = spawn_reader_notifying(reader, DEFAULT_CAPACITY, move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let Ok(mut output) = chunks.recv_timeout(FIRST_OUTPUT_TIMEOUT) else {
        eprintln!(
            "skipping: pty produced no output within {FIRST_OUTPUT_TIMEOUT:?}; \
             this environment cannot run a pseudoconsole"
        );
        return;
    };
    let mut chunks_received = 1usize;

    let status = wait_for_exit(&mut session, TIMEOUT);
    assert_eq!(status.code(), Some(0), "unexpected exit status: {status:?}");
    drop(session);
    loop {
        match chunks.recv_timeout(TIMEOUT) {
            Ok(chunk) => {
                chunks_received += 1;
                output.extend_from_slice(&chunk);
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("pty output channel never disconnected"),
        }
    }

    // One notification per chunk plus one after the sender was dropped, so a
    // UI woken by the last event observes the disconnection.
    let deadline = Instant::now() + Duration::from_secs(5);
    while notifications.load(Ordering::SeqCst) < chunks_received + 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        notifications.load(Ordering::SeqCst),
        chunks_received + 1,
        "expected an EOF notification after {chunks_received} chunks"
    );
    assert!(
        String::from_utf8_lossy(&output).contains("notify-marker"),
        "missing output"
    );
}
