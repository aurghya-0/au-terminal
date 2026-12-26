//! Platform-neutral pty session types.

use std::io::{self, Read, Write};

use crate::command::ShellCommand;

/// Size of the terminal in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtySize {
    /// Number of rows (lines).
    pub rows: u16,
    /// Number of columns (cells per line).
    pub cols: u16,
}

impl PtySize {
    /// A conventional 80x24 terminal.
    pub const DEFAULT: Self = Self { rows: 24, cols: 80 };

    /// Creates a size from a row/column pair.
    pub fn new(rows: u16, cols: u16) -> Self {
        Self { rows, cols }
    }
}

/// Exit status of the process running in the pty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    code: Option<i32>,
}

impl ExitStatus {
    /// Builds a status from an exit code (`None` if killed by a signal
    /// without one).
    pub fn new(code: Option<i32>) -> Self {
        Self { code }
    }

    /// The exit code, if the process reported one.
    pub fn code(&self) -> Option<i32> {
        self.code
    }

    /// Whether the process exited successfully.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// A live pseudo terminal with a child process attached to it.
///
/// Dropping a live session kills the whole process tree and closes every
/// handle. A child that was already reaped is not signalled again.
pub struct Session {
    // Fields drop after `Session::drop` kills the child. Close the pty
    // handles before reaping: on macOS a killed session leader can block in
    // ttydrain while a master handle remains open.
    writer: PtyWriter,
    reader: Option<PtyReader>,
    child: Child,
}

impl Session {
    /// Spawns `command` attached to a new pty of `size`.
    ///
    /// # Errors
    /// Returns an error if the pty or the child process cannot be created.
    pub fn spawn(size: PtySize, command: &ShellCommand) -> io::Result<Self> {
        let parts = crate::platform::spawn(size, command)?;
        Ok(Self {
            child: Child { inner: parts.child },
            writer: PtyWriter {
                inner: parts.writer,
            },
            reader: Some(PtyReader {
                inner: parts.reader,
            }),
        })
    }

    /// Moves the output side out of the session, e.g. to drain it on a
    /// reader thread. Returns `None` on the second call.
    pub fn take_reader(&mut self) -> Option<PtyReader> {
        self.reader.take()
    }

    /// Writes input (keystrokes, pastes) to the terminal.
    ///
    /// # Errors
    /// Returns an error if the pty has been closed.
    pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.writer.write_all(data)
    }

    /// Clones the input pipe for a dedicated background writer thread.
    ///
    /// # Errors
    /// Returns an error if the pty input handle cannot be duplicated.
    pub fn clone_input(&self) -> io::Result<PtyInput> {
        Ok(PtyInput {
            inner: self.writer.inner.clone_input()?,
        })
    }

    /// Informs the terminal and the child of a new window size.
    ///
    /// # Errors
    /// Returns an error if the pty has been closed.
    pub fn resize(&mut self, size: PtySize) -> io::Result<()> {
        self.writer.resize(size)
    }

    /// Access to the child process for waiting or killing.
    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Kill a still-live process tree *before* the pty handles close: on
        // Windows the job object owns the tree, on Unix closing the master
        // would only hang up the session.
        let _ = self.child.kill();
    }
}

/// Output side of the pty.
pub struct PtyReader {
    inner: crate::platform::Reader,
}

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// Input side of the pty.
struct PtyWriter {
    inner: crate::platform::Writer,
}

impl PtyWriter {
    fn resize(&mut self, size: PtySize) -> io::Result<()> {
        self.inner.resize(size)
    }
}

impl Write for PtyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A cloned input pipe that can be owned by a background writer thread.
pub struct PtyInput {
    inner: crate::platform::PipeWriter,
}

impl Write for PtyInput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Handle to the child process running inside the pty.
pub struct Child {
    inner: crate::platform::Child,
}

impl Child {
    /// Process id of the child, or 0 on Unix after it has been reaped.
    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    /// Checks whether the child has exited without blocking.
    ///
    /// # Errors
    /// Returns an error if the process state cannot be queried.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.inner.try_wait()
    }

    /// Blocks until the child has exited.
    ///
    /// # Errors
    /// Returns an error if the process state cannot be queried.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.inner.wait()
    }

    /// Kills the child and, where the platform supports it, its whole
    /// process tree.
    ///
    /// # Errors
    /// Returns an error if the kill request itself fails.
    pub fn kill(&mut self) -> io::Result<()> {
        self.inner.kill()
    }
}
