# Platform notes

Per-OS quirks, workarounds and things to test by hand. See `plan.md` §6 for the
high-level platform strategy.

## Windows

### ConPTY

- `CreatePseudoConsole` + `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` is the only pty
  mechanism (no winpty fallback). The pseudoconsole handle must be released
  with `ClosePseudoConsole`, **not** `CloseHandle`.
- The two pipe ends passed to `CreatePseudoConsole` belong to the
  pseudoconsole afterwards; close them only after `CreateProcessW` (as the
  documented sample does), then close our copies so the pty reaches EOF once
  the console host exits. Closing them right after `CreatePseudoConsole`
  leaves the child unable to attach.
- `UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, ...)` takes
  the **`HPCON` handle value itself** in `lpValue`, not a pointer to it.
  Passing `&hpc` makes `CreateProcessW` succeed but the child dies during
  startup with `0xc0000142` ("Application Error" dialog from the hosted app).
- Set `STARTF_USESTDHANDLES` with all three `hStd*` handles set to
  `INVALID_HANDLE_VALUE`. Without it the child inherits the parent's stdio
  handles and writes straight to the hosting app's console or redirected
  files instead of the pty. This is especially visible in tests run from a
  terminal, where the shell's output leaks into the test runner's console.
- A pipe read reports `ERROR_BROKEN_PIPE` instead of EOF when the console host
  exits; `au-pty` maps that to `Ok(0)`.
- **Headless/sandboxed sessions:** the pty integration tests still skip with a
  message if no first output arrives within 20 s, as a safety net for
  environments where ConPTY genuinely cannot start. (An earlier note blamed
  such an environment for ConPTY producing no output; that turned out to be
  the two bugs above.)

### Process tree cleanup

- The shell is assigned to a job object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so dropping the last handle kills the
  whole tree, including grandchildren. If the assignment fails (e.g. a host
  that disallows it) `au-pty` logs a warning and falls back to terminating the
  direct child only.
- Nested jobs are allowed on Windows 8+, so running inside another job (IDE,
  CI sandbox) is fine.

### DPI and window scaling

- The window requests per-monitor DPI awareness via `winit` (default manifest
  behavior). The base font size (`font.size`, 16 by default) is multiplied by
  the window scale factor, so at 150% scaling the renderer asks `au-text` for
  a 24 physical-pixel default font and recomputes the cell metrics from the
  real font.
- `WindowEvent::ScaleFactorChanged` is followed (not always immediately) by
  `Resized`; `au-app` handles both and re-syncs the grid/PTY on each. A
  transient extra PTY resize is harmless (terminal reflow handles it), and
  syncing in both handlers keeps platforms that only send one event correct.
- Dragging the window between monitors with different scaling resets the
  atlas shelf (glyphs are re-rasterized at the new size); stale atlas texels
  are never referenced again.

### Console details

- ConPTY reflows on resize and redraws heavily; expect redundant output in the
  parser (M2). `au-core` tracks per-row damage and `au-render` rebuilds only
  damaged rows, so redundant ConPTY redraws mostly cost parser time, not
  glyph shaping.
- Alt-screen handling by ConPTY has known quirks; test resize during
  alt-screen explicitly.

## Linux

- Pty master reads return `EIO` after the slave side closes; `au-pty` treats
  it as EOF (same as macOS does with its own error).
- X11 vs Wayland differences (clipboard, fractional scaling) are handled at
  the `winit` level in `au-app`; test both.
- `arboard` is built without its optional `wayland-data-control` feature and
  `au-core` maps all OSC 52 targets to the system clipboard, so under native
  Wayland clipboard support goes through XWayland/X11 for now and primary
  selection is not mapped yet (M6 hardening).

## Clipboard and hyperlinks (all OSes)

- `arboard` opens the system clipboard lazily on first copy/paste/OSC 52
  action. If no interactive clipboard is available (headless session, CI) the
  failure is logged with `tracing::warn!` and the action becomes a no-op;
  the app does not crash.
- OSC 52 writes and queries are denied by default; allow them via `clipboard.osc52 = "allow"` (or `"ask"`) in the config, or `--allow-osc52`.
- OSC 8 links open in the default handler only for `http`, `https` and
  `mailto`: `rundll32 url.dll,FileProtocolHandler` on Windows, `open` on
  macOS, `xdg-open` on Linux. Missing handlers log a warning. There is no
  confirmation prompt yet.
- Manual per-OS verification lives in
  [DAILY-DRIVER.md](DAILY-DRIVER.md).

## Configuration hot reload (all OSes)

- `au-config` watches the directory containing the config file and the
  resolved theme file's directory with `notify` (`ReadDirectoryChangesW` on
  Windows, inotify on Linux, FSEvents on macOS). While the config directory
  does not exist yet, the nearest existing ancestor is watched and the watch
  is re-armed after every reload so a newly created directory is followed.
- Watch events are coalesced through a capacity-1 bounded channel into the
  winit event loop; reloads happen on the UI thread. `au-config` also
  debounces callbacks for a short quiet period (60 ms) so an editor that
  truncates a file before writing its new contents does not expose a
  transient empty or half-written save to the reload.
- Theme/font/policy/cursor blink/wheel lines apply live. Invalid or partial
  saves log a warning and keep the last good config (startup errors fall back
  to defaults instead); fixing the file applies on the next save. Deleting
  the default config reverts to defaults; deleting an explicit `--config`
  file keeps the current config until it is recreated.
- `general.shell`, `general.working_directory` and `general.scrollback` are
  read when starting a session/terminal, so changes apply on next launch.
- WSL2: changes made by Windows applications under `/mnt/c` may not emit
  inotify events, so hot reload may not fire there; restart `au` after edits.
- Editing the target of a symlinked config/theme located outside the watched
  directories may not trigger a reload.

## macOS

- `forkpty` behaves like Linux; the same EOF mapping applies.
- Option-as-Meta and IME preedit need explicit config/UX work (M6).
