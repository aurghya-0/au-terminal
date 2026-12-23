# Platform notes

Per-OS quirks, workarounds and things to test by hand. See `plan.md` §6 for the
high-level platform strategy.

## Windows

### ConPTY

- `CreatePseudoConsole` + `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` is the only pty
  mechanism (no winpty fallback). The pseudoconsole handle must be released
  with `ClosePseudoConsole`, **not** `CloseHandle`.
- The two pipe ends passed to `CreatePseudoConsole` belong to the
  pseudoconsole afterwards; our ends must be closed by us, or the pty never
  reaches EOF.
- A pipe read reports `ERROR_BROKEN_PIPE` instead of EOF when the console host
  exits; `au-pty` maps that to `Ok(0)`.
- **Sandboxed/headless environments:** in some non-interactive sessions the
  ConPTY host starts (a `conhost.exe` appears) but never emits any output and
  the child hangs. This reproduces with a plain ctypes implementation of
  Microsoft's sample, so it is an environment limitation, not an `au-pty` bug.
  The pty integration tests detect it (no first output within 20 s) and skip
  with a message instead of hanging.

### Process tree cleanup

- The shell is assigned to a job object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so dropping the last handle kills the
  whole tree, including grandchildren. If the assignment fails (e.g. a host
  that disallows it) `au-pty` logs a warning and falls back to terminating the
  direct child only.
- Nested jobs are allowed on Windows 8+, so running inside another job (IDE,
  CI sandbox) is fine.

### Console details

- ConPTY reflows on resize and redraws heavily; expect redundant output in the
  parser (M2) and batch/damage-track it.
- Alt-screen handling by ConPTY has known quirks; test resize during
  alt-screen explicitly.

## Linux

- Pty master reads return `EIO` after the slave side closes; `au-pty` treats
  it as EOF (same as macOS does with its own error).
- X11 vs Wayland differences (clipboard, fractional scaling) are handled at
  the `winit` level in `au-app`; test both.

## macOS

- `forkpty` behaves like Linux; the same EOF mapping applies.
- Option-as-Meta and IME preedit need explicit config/UX work (M5/M6).
