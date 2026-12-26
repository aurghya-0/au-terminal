//! Unix pseudo terminal implementation (`forkpty` + `execv`).
//!
//! `forkpty` gives the child a fresh session with the pty slave as its
//! controlling terminal and as stdin/stdout/stderr. After the fork the child
//! may only perform async-signal-safe work before `exec`, so all strings,
//! PATH resolution and the argv pointer array are prepared beforehand and
//! nothing allocates in that branch.

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::pty::{ForkptyResult, Winsize, forkpty};
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::command::ShellCommand;
use crate::pty::{ExitStatus, PtySize};

/// The pieces of a spawned session, as the platform-neutral layer expects.
pub(crate) struct Spawned {
    pub(crate) reader: Reader,
    pub(crate) writer: Writer,
    pub(crate) child: Child,
}

/// Output side of the pty master.
pub(crate) struct Reader {
    pipe: File,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.pipe.read(buf) {
            // Linux reports EIO instead of EOF once the slave side is gone.
            Err(err) if err.raw_os_error() == Some(Errno::EIO as i32) => Ok(0),
            other => other,
        }
    }
}

/// Input side of the pty master; also used to update the window size.
pub(crate) struct Writer {
    pipe: File,
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pipe.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

/// Write-only duplicate of the pty input pipe for a background writer.
pub(crate) struct PipeWriter {
    pipe: File,
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pipe.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

impl Writer {
    pub(crate) fn clone_input(&self) -> io::Result<PipeWriter> {
        Ok(PipeWriter {
            pipe: self.pipe.try_clone()?,
        })
    }

    pub(crate) fn resize(&mut self, size: PtySize) -> io::Result<()> {
        let winsize = Winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the fd is a valid pty master and TIOCSWINSZ only copies the
        // winsize struct into the kernel.
        let rc = unsafe {
            nix::libc::ioctl(
                self.pipe.as_raw_fd(),
                nix::libc::TIOCSWINSZ,
                &raw const winsize,
            )
        };
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// The shell process; `forkpty` makes it a session and process-group leader.
pub(crate) struct Child {
    /// Cleared once `waitpid` has reaped the child, so a reused PID is never
    /// signalled.
    pid: Option<Pid>,
    status: Option<ExitStatus>,
}

impl Child {
    pub(crate) fn pid(&self) -> u32 {
        self.pid.map_or(0, |pid| pid.as_raw().cast_unsigned())
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let pid = self.pid.expect("unreaped child has a pid");
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)).map_err(nix_err)? {
            WaitStatus::StillAlive => Ok(None),
            status => {
                let status = exit_status(status);
                self.reaped(status);
                Ok(Some(status))
            }
        }
    }

    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let pid = self.pid.expect("unreaped child has a pid");
        let status = exit_status(waitpid(pid, None).map_err(nix_err)?);
        self.reaped(status);
        Ok(status)
    }

    fn reaped(&mut self, status: ExitStatus) {
        self.pid = None;
        self.status = Some(status);
    }

    pub(crate) fn kill(&mut self) -> io::Result<()> {
        let Some(pid) = self.pid else {
            return Ok(());
        };
        // The shell leads its own session and process group, so the group
        // signal reaches its jobs as well. A missing group just means the
        // shell already exited.
        match killpg(pid, Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(err) => return Err(nix_err(err)),
        }
        match kill(pid, Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(err) => Err(nix_err(err)),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.pid.is_none() {
            return;
        }
        let _ = self.kill();
        if let Some(pid) = self.pid
            && let Ok(WaitStatus::StillAlive) = waitpid(pid, Some(WaitPidFlag::WNOHANG))
        {
            // On macOS a killed session leader can stay in ttydrain until its
            // pty master closes or is drained. Reap it in the background so
            // dropping a session never blocks.
            let _ = std::thread::Builder::new()
                .name("au-pty-reaper".into())
                .spawn(move || {
                    let _ = waitpid(pid, None);
                });
        }
    }
}

/// Spawns `command` attached to a new pty of `size`.
pub(crate) fn spawn(size: PtySize, command: &ShellCommand) -> io::Result<Spawned> {
    let winsize = Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    // Prepare the exec data before forking: the child must not allocate.
    let resolved = resolve_program(&command.program);
    let program = path_cstring(&resolved)?;
    let mut c_args: Vec<CString> = Vec::with_capacity(command.args.len() + 1);
    c_args.push(program.clone());
    for arg in &command.args {
        c_args.push(os_cstring(OsStr::new(arg))?);
    }
    let mut argv: Vec<*const nix::libc::c_char> = c_args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(std::ptr::null());
    let cwd = command.cwd.as_deref().map(path_cstring).transpose()?;

    // SAFETY: in the child branch below only chdir/execv/_exit run, which are
    // async-signal-safe; every string and the argv pointer array were
    // allocated before the fork.
    let result = unsafe { forkpty(&winsize, None) }.map_err(nix_err)?;

    match result {
        ForkptyResult::Parent { child, master } => {
            // `master` was already the slave's peer; the child holds the
            // slave side, so hanging it up signals the session on drop.
            let master = File::from(master);
            let reader = Reader {
                pipe: master.try_clone()?,
            };
            let writer = Writer { pipe: master };
            Ok(Spawned {
                reader,
                writer,
                child: Child {
                    pid: Some(child),
                    status: None,
                },
            })
        }
        ForkptyResult::Child => {
            if let Some(cwd) = &cwd {
                // SAFETY: plain syscall with a valid C string.
                if unsafe { nix::libc::chdir(cwd.as_ptr()) } != 0 {
                    // SAFETY: `_exit` is async-signal-safe.
                    unsafe { nix::libc::_exit(126) };
                }
            }
            // SAFETY: `program` and the null-terminated `argv` array were
            // prepared before the fork; only returns on failure.
            unsafe { nix::libc::execv(program.as_ptr(), argv.as_ptr()) };
            // SAFETY: `_exit` is async-signal-safe and skips atexit handlers
            // inherited from the parent.
            unsafe { nix::libc::_exit(127) }
        }
    }
}

/// Resolves a bare program name on `PATH` before forking so the child can
/// call `execv` directly.
fn resolve_program(program: &Path) -> PathBuf {
    if program.as_os_str().as_bytes().contains(&b'/') {
        return program.to_path_buf();
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        let executable = std::fs::metadata(&candidate)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
        if executable {
            return candidate;
        }
    }
    program.to_path_buf()
}

/// Converts a path to a C string.
fn path_cstring(path: &Path) -> io::Result<CString> {
    os_cstring(path.as_os_str())
}

/// Converts an OS string to a C string, rejecting interior nuls.
fn os_cstring(text: &OsStr) -> io::Result<CString> {
    CString::new(text.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("argument contains a nul byte: {}", text.display()),
        )
    })
}

/// Maps a `WaitStatus` to our portable exit status.
fn exit_status(status: WaitStatus) -> ExitStatus {
    match status {
        WaitStatus::Exited(_, code) => ExitStatus::new(Some(code)),
        // Same convention shells use for `$?`.
        WaitStatus::Signaled(_, signal, _) => ExitStatus::new(Some(128 + signal as i32)),
        _ => ExitStatus::new(None),
    }
}

/// Converts a nix errno into an `io::Error`.
fn nix_err(err: Errno) -> io::Error {
    io::Error::from_raw_os_error(err as i32)
}
