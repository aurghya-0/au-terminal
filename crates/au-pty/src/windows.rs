//! Windows pseudo console (`ConPTY`) implementation.
//!
//! Handle ownership follows the `ConPTY` contract: the two pipe ends handed to
//! [`CreatePseudoConsole`] belong to the pseudoconsole afterwards, our ends of
//! the other two pipes become the [`Reader`]/[`Writer`], and the pseudoconsole
//! handle itself is closed with [`ClosePseudoConsole`] (not `CloseHandle`).
//! The child process tree lives in a job object configured with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so dropping the last handle to the job
//! terminates every process the shell started.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::ptr;

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::command::ShellCommand;
use crate::pty::{ExitStatus, PtySize};

/// `ERROR_BROKEN_PIPE`: what a pipe read reports once the other end closed.
const ERROR_BROKEN_PIPE: i32 = 109;

/// The pieces of a spawned session, as the platform-neutral layer expects.
pub(crate) struct Spawned {
    pub(crate) reader: Reader,
    pub(crate) writer: Writer,
    pub(crate) child: Child,
}

/// Owns a Win32 handle and closes it exactly once.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned exclusively by this value.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// SAFETY: Win32 handles are not thread-affine; ownership simply moves.
unsafe impl Send for OwnedHandle {}

/// Owns a pseudoconsole handle, which must be released with
/// `ClosePseudoConsole` rather than `CloseHandle`.
struct Hpcon(HPCON);

impl Drop for Hpcon {
    fn drop(&mut self) {
        // SAFETY: owned exclusively here. The session kills the child before
        // dropping the writer, so the console has no live clients left.
        unsafe { ClosePseudoConsole(self.0) };
    }
}

/// Keeps a process-attribute list alive and deletes it on drop.
struct AttributeList {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    _buf: Vec<u8>,
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized successfully and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

/// Output side of the pseudoconsole.
pub(crate) struct Reader {
    pipe: File,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.pipe.read(buf) {
            // The console host closes its end when the session ends; a pipe
            // reports that as `ERROR_BROKEN_PIPE`, which is our EOF.
            Err(err) if err.raw_os_error() == Some(ERROR_BROKEN_PIPE) => Ok(0),
            other => other,
        }
    }
}

/// Input side of the pseudoconsole; also owns the handle used to resize it.
pub(crate) struct Writer {
    pipe: File,
    conpty: Hpcon,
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
        // SAFETY: the pseudoconsole handle is valid for the lifetime of self.
        unsafe { ResizePseudoConsole(self.conpty.0, coord(size)) }.map_err(win_err)
    }
}

/// The shell process and the job object that owns its whole tree.
pub(crate) struct Child {
    process: OwnedHandle,
    job: Option<OwnedHandle>,
    pid: u32,
}

impl Child {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    fn exit_code(&self) -> io::Result<u32> {
        let mut code = 0u32;
        // SAFETY: the process handle is valid for the lifetime of self.
        unsafe { GetExitCodeProcess(self.process.0, &raw mut code) }.map_err(win_err)?;
        Ok(code)
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        // SAFETY: the process handle is valid for the lifetime of self.
        match unsafe { WaitForSingleObject(self.process.0, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => Ok(Some(ExitStatus::new(Some(self.exit_code()?.cast_signed())))),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        // SAFETY: the process handle is valid for the lifetime of self.
        if unsafe { WaitForSingleObject(self.process.0, INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ExitStatus::new(Some(self.exit_code()?.cast_signed())))
    }

    pub(crate) fn kill(&mut self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        if let Some(job) = &self.job {
            // SAFETY: the job handle is valid; this terminates every process
            // still attached to it, i.e. the whole tree.
            return unsafe { TerminateJobObject(job.0, 1) }.map_err(win_err);
        }
        // SAFETY: the process handle is valid; it has not exited (checked
        // above), so termination is expected to succeed.
        unsafe { TerminateProcess(self.process.0, 1) }.map_err(win_err)
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.job.is_none() {
            // No job object (setup failed): at least take the direct child
            // down with us.
            // SAFETY: best-effort termination of our own child process.
            unsafe {
                let _ = TerminateProcess(self.process.0, 1);
            }
        }
        // Dropping `job` closes the last handle, which kills the tree due to
        // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    }
}

/// Spawns `command` attached to a new pseudoconsole of `size`.
pub(crate) fn spawn(size: PtySize, command: &ShellCommand) -> io::Result<Spawned> {
    // 1. Pipes connecting the pseudoconsole to us.
    let mut input_read = HANDLE::default();
    let mut input_write = HANDLE::default();
    let mut output_read = HANDLE::default();
    let mut output_write = HANDLE::default();
    // SAFETY: out-parameters are valid locals; default security attributes.
    unsafe { CreatePipe(&raw mut input_read, &raw mut input_write, None, 0) }.map_err(win_err)?;
    // SAFETY: same as above.
    if let Err(err) = unsafe { CreatePipe(&raw mut output_read, &raw mut output_write, None, 0) } {
        // SAFETY: the first pipe's handles are owned here and unused so far.
        unsafe {
            let _ = CloseHandle(input_read);
            let _ = CloseHandle(input_write);
        }
        return Err(win_err(err));
    }

    // Wrap our ends in `File` immediately so every handle is closed exactly
    // once, including along the error paths below.
    // SAFETY: both handles are freshly created, owned, and not used elsewhere.
    let (input_write, output_read) = unsafe {
        (
            File::from_raw_handle(input_write.0 as RawHandle),
            File::from_raw_handle(output_read.0 as RawHandle),
        )
    };

    // 2. The pseudoconsole takes ownership of the conpty-side ends.
    // SAFETY: handles are valid and consumed by the call on success.
    let conpty = match unsafe { CreatePseudoConsole(coord(size), input_read, output_write, 0) } {
        Ok(conpty) => Hpcon(conpty),
        Err(err) => {
            // SAFETY: the conpty-side ends are still ours on failure.
            unsafe {
                let _ = CloseHandle(input_read);
                let _ = CloseHandle(output_write);
            }
            return Err(win_err(err));
        }
    };
    // Keep the pseudoconsole-side pipe ends open until after the child has
    // been created (as the documented sample does), then close them so the
    // pty reaches EOF once the console host exits.
    let _conpty_ends = (OwnedHandle(input_read), OwnedHandle(output_write));

    // 3. Attribute list carrying the pseudoconsole into the child.
    let attrs = conpty_attribute_list(&conpty)?;

    // 4. Start the shell inside the pseudoconsole.
    // SAFETY: STARTUPINFOEXW is a plain Win32 struct; zero is its valid
    // initial state apart from the fields set below.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb =
        u32::try_from(size_of::<STARTUPINFOEXW>()).expect("STARTUPINFOEXW size fits in a u32");
    // Force the standard handles to be invalid so that the console subsystem
    // fills them from the pseudoconsole. Without this, the child inherits the
    // parent's stdio handles and writes straight to the parent's console (or
    // redirected files) instead of the pty.
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    si.lpAttributeList = attrs.list;

    let mut cmdline = command_line(command);
    let cwd = command.cwd.as_ref().map(|dir| wide(dir.as_os_str()));
    let cwd = cwd
        .as_ref()
        .map_or(PCWSTR::null(), |wide| PCWSTR(wide.as_ptr()));

    let mut process_info = PROCESS_INFORMATION::default();
    // SAFETY: every pointer refers to live local data; handles are not
    // inherited because the pseudoconsole travels via the attribute list.
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT,
            None,
            cwd,
            &raw const si.StartupInfo,
            &raw mut process_info,
        )
    }
    .map_err(win_err)?;

    // SAFETY: the thread handle is not needed; the process handle is owned by
    // the `Child` from here on.
    let process = unsafe {
        let _ = CloseHandle(process_info.hThread);
        OwnedHandle(process_info.hProcess)
    };
    let pid = process_info.dwProcessId;

    // 5. Put the shell in a kill-on-close job object so no descendant
    // survives the terminal.
    let job = match create_job(&process) {
        Ok(job) => Some(job),
        Err(err) => {
            tracing::warn!(
                %err,
                "job object setup failed; falling back to killing only the shell"
            );
            None
        }
    };

    Ok(Spawned {
        reader: Reader { pipe: output_read },
        writer: Writer {
            pipe: input_write,
            conpty,
        },
        child: Child { process, job, pid },
    })
}

/// Creates and initializes the attribute list that carries `conpty` into the
/// child process.
fn conpty_attribute_list(conpty: &Hpcon) -> io::Result<AttributeList> {
    let mut attr_size = 0usize;
    // SAFETY: first call with a null list is the documented way to query the
    // required size; it fails with ERROR_INSUFFICIENT_BUFFER by design.
    let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &raw mut attr_size) };
    let mut attr_buf = vec![0u8; attr_size];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast());
    // SAFETY: the buffer holds the requested number of bytes.
    unsafe { InitializeProcThreadAttributeList(Some(attr_list), 1, None, &raw mut attr_size) }
        .map_err(win_err)?;
    let attrs = AttributeList {
        list: attr_list,
        _buf: attr_buf,
    };
    // SAFETY: the list is initialized, and `conpty.0` outlives the call.
    // `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` takes the `HPCON` handle value
    // itself in `lpValue`, not a pointer to it.
    unsafe {
        UpdateProcThreadAttribute(
            attrs.list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(ptr::without_provenance(conpty.0.0.cast_unsigned())),
            size_of::<HPCON>(),
            None,
            None,
        )
    }
    .map_err(win_err)?;
    Ok(attrs)
}

/// Creates a job object that kills its processes when the last handle closes,
/// and assigns `process` to it.
fn create_job(process: &OwnedHandle) -> windows::core::Result<OwnedHandle> {
    // SAFETY: plain Win32 calls with valid handles and correct buffer sizes.
    unsafe {
        let job = OwnedHandle(CreateJobObjectW(None, None)?);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&info).cast(),
            u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                .expect("job information size fits in a u32"),
        )?;
        AssignProcessToJobObject(job.0, process.0)?;
        Ok(job)
    }
}

/// Converts a size to the `COORD` the console APIs expect (X = columns).
fn coord(size: PtySize) -> COORD {
    COORD {
        X: i16::try_from(size.cols).unwrap_or(i16::MAX),
        Y: i16::try_from(size.rows).unwrap_or(i16::MAX),
    }
}

/// UTF-16 with a terminating nul, as expected by Win32 wide-char APIs.
fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

/// Builds the `CreateProcessW` command line for `command`.
fn command_line(command: &ShellCommand) -> Vec<u16> {
    let mut line = String::new();
    append_arg(&mut line, &command.program.to_string_lossy());
    for arg in &command.args {
        line.push(' ');
        append_arg(&mut line, arg);
    }
    wide(OsStr::new(&line))
}

/// Quotes one argument following the `CommandLineToArgvW` rules.
fn append_arg(line: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                line.push('\\');
            }
            '"' => {
                // Backslashes before a quote must be doubled, plus one to
                // escape the quote itself.
                for _ in 0..=backslashes {
                    line.push('\\');
                }
                backslashes = 0;
                line.push('"');
            }
            ch => {
                backslashes = 0;
                line.push(ch);
            }
        }
    }
    // Trailing backslashes must be doubled or they would escape the closing
    // quote.
    for _ in 0..backslashes {
        line.push('\\');
    }
    line.push('"');
}

/// Converts a `windows` error into an `io::Error`.
fn win_err(err: windows::core::Error) -> io::Error {
    io::Error::other(err)
}

#[cfg(test)]
mod tests {
    use super::append_arg;

    #[test]
    fn quotes_arguments_like_command_line_to_argv() {
        let mut line = String::new();
        append_arg(&mut line, r"C:\Program Files\PowerShell\pwsh.exe");
        assert_eq!(line, r#""C:\Program Files\PowerShell\pwsh.exe""#);

        let mut line = String::new();
        append_arg(&mut line, r"C:\dir with space\");
        assert_eq!(line, r#""C:\dir with space\\""#);

        let mut line = String::new();
        append_arg(&mut line, "say \"hi\"");
        assert_eq!(line, r#""say \"hi\"""#);

        let mut line = String::new();
        append_arg(&mut line, "-NoLogo");
        assert_eq!(line, "-NoLogo");
    }
}
