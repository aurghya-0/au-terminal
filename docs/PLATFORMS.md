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
- The output pipe does **not** reach EOF just because the child exited: the
  console host keeps it open until the pseudoconsole is closed. `au-app`
  therefore drops the session (which calls `ClosePseudoConsole` and flushes
  pending output) as soon as `try_wait` reports exit, but keeps the output
  receiver alive and keeps draining until the channel disconnects; the exit
  title is applied only then. `spawn_reader_notifying` drops its sender before
  its final notification so that wakeup observes disconnection.
- Exit codes are the 32-bit Win32 process exit code reinterpreted as signed
  `i32` (e.g. `exit /b -1` reports `-1`, `exit /b 259` reports `259`); Win32
  does not truncate exit codes to eight bits the way Unix shells do.
- Resizing with `ResizePseudoConsole` while the child is on the alternate
  screen works: the child sees the new dimensions (`Console.WindowWidth` /
  `WindowHeight` update), ConPTY emits `CSI 8 ; rows ; cols t` followed by a
  repaint that clears each line with `CSI K`, and after the app leaves the
  alternate screen the primary screen is intact. `au-core` ignores the
  `CSI ... t` window request (the app already resized the grid) and clamps /
  expands the alternate screen without reflow.
- Redraw storms stay bounded by the reader channel (default capacity 64
  chunks); the reader thread blocks under backpressure, and
  `ResizePseudoConsole` plus session teardown do not hang while the output
  pipe is full or the reader thread is parked on a full channel.
- Covered by `crates/au-pty/tests/shell_roundtrip.rs` (exit code table,
  trailing output after close, storm backpressure, prompt drop under storm,
  EOF notification) and `crates/au-app/tests/conpty_edges.rs` (resize during
  the alternate screen).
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
- Wayland fractional scaling: winit negotiates `wp_fractional_scale_v1` (when
  the compositor offers it), reports fractional `scale_factor()` values, sets
  the `wp_viewport` destination and returns physical `inner_size()`. The
  renderer sizes the swapchain from those physical pixels and multiplies the
  base font size by the fractional factor (for example 20 px at 125%, 24 px at
  150% and 28 px at 175%). `au-app` reconciles scale and physical size in
  both `ScaleFactorChanged` and `Resized` (platforms may deliver them in
  either order or only one), reflows every tab/PTY once after the final grid
  size is known, and clears the cached IME cursor rectangle so winit
  recomputes its logical position with the new scale. Compositors without
  `wp_fractional_scale_v1` fall back to winit's integer buffer scale and
  compositor scaling, which is functional but can look slightly softer.

### Window icon

- `au-app` embeds `assets/icon-256.png` at compile time, decodes it once to
  256×256 RGBA and passes `winit::window::Icon` to every new window. Windows
  also sets it as the large taskbar icon; X11 sets `_NET_WM_ICON`. Wayland has
  no client-provided window icon and macOS window icons come from the app
  bundle, so those platforms ignore this runtime icon and receive desktop/
  bundle icons during M7 packaging. The executable file icon on Windows is
  likewise a packaging resource (M7).

### Console details

- ConPTY reflows on resize and redraws heavily; expect redundant output in the
  parser (M2). `au-core` tracks per-row damage and `au-render` rebuilds only
  damaged rows, so redundant ConPTY redraws mostly cost parser time, not
  glyph shaping.
- Alt-screen handling by ConPTY has known quirks (see the resize notes above);
  the automated test covers size propagation and screen consistency, but the
  visual pass in `DAILY-DRIVER.md` with real full-screen apps is still manual.

## Linux

- Pty master reads return `EIO` after the slave side closes; `au-pty` treats
  it as EOF (same as macOS does with its own error).
- Unix spawn resolves a bare program name on `PATH` in the parent before
  `forkpty`; the child calls `execv` with a prebuilt argv array, so no
  allocating libc helper runs after the fork.
- Reaping a Unix child clears its stored PID before session drop, so a reused
  PID is never signalled; dropping a live session still SIGKILLs its process
  group.
- X11 vs Wayland differences (clipboard, fractional scaling) are handled at
  the `winit` level in `au-app`; test both. Under fractional Wayland scaling,
  `au-app` consumes winit's fractional scale factor and physical size in both
  scale and resize events; verify crisp text, aligned cells/pointer/IME cursor
  and a single final grid/PTY reflow.
- `arboard` is built without its optional `wayland-data-control` feature, so
  its Linux backend uses X11; under native Wayland clipboard and primary
  support therefore go through XWayland, and fail safely when unavailable.
- On X11, OSC 52 `c` and explicit copy/paste use `CLIPBOARD`; OSC 52 `p` and
  `s` use `PRIMARY` (`s` defaults to primary because au has no xterm
  `selectToClipboard` mode; secondary `q` is not implemented). Releasing a
  left-button selection publishes non-empty selection text to `PRIMARY`.
  Middle-click pastes `PRIMARY` with normal bracketed-paste handling only
  when the active application has mouse reporting off; with reporting on it
  is sent to the application, and clicks over chrome are ignored.

## Clipboard and hyperlinks (all OSes)

- On X11, selecting text publishes it to `PRIMARY` on left-button release;
  middle-click pastes `PRIMARY` when mouse reporting is off. Explicit
  copy/paste shortcuts use `CLIPBOARD`. OSC 52 `c` targets `CLIPBOARD` and
  `p`/`s` target `PRIMARY`; non-X11 hosts map every target to the system
  clipboard.
- `arboard` opens the system clipboard/primary selections lazily on first
  copy/paste/OSC 52 action. If no interactive clipboard is available
  (headless session, CI, or native Wayland without XWayland) the failure is
  logged with `tracing::warn!` and the action becomes a no-op; the app does
  not crash.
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
- A killed session leader can remain in the kernel's tty-drain path while a
  pty master handle is open and its output is not being read. `Session` closes
  its pty handles before reaping and does not block on `waitpid` in `Drop`;
  a still-live child is reaped by a background `au-pty-reaper` thread.
- Reaped children clear their PID before session drop, so drop only signals a
  still-live child.
- With IME enabled, macOS routes dead keys and Option-composed characters
  through `Ime::Preedit`/`Ime::Commit`; `au-app` shows the preedit inline and
  sends the committed UTF-8 text to the shell.
- `general.option_as_meta = "none" | "left" | "right" | "both"` maps to
  winit's macOS `OptionAsAlt` setting (`none` by default, keeping Option's
  compose/dead-key behavior). When a selected Option key acts as Meta, winit
  rewrites its events to the unmodified layout character with Alt set, so
  `au-input` produces the usual `ESC` prefix. The setting applies live on
  config reload (macOS only; other platforms ignore it).

## IME and dead keys (all OSes)

- The window enables IME (`set_ime_allowed(true)`, purpose `Terminal`) and
  anchors the candidate window at the terminal cursor cell via
  `set_ime_cursor_area`, updated when the cursor moves, the grid resizes or
  font metrics change.
- Composition text (`Ime::Preedit`) is rendered by `au-render` as an overlay
  starting at the live cursor cell: grapheme clusters are laid out like grid
  cells (wide clusters take two), wrapped at the right edge, clipped at the
  bottom, underlined, and the IME cursor byte range is reversed. The normal
  block cursor is hidden while composing.
- `Ime::Commit` clears the overlay and writes the UTF-8 text to the PTY as
  typed input (no bracketed-paste markers). Clearing events (`Preedit("")`,
  `Disabled`) and focus loss drop the overlay and restore the cells beneath.
  A pending OSC 52 `ask` prompt suppresses composition and commit.
- On Windows and X11, layout dead keys are composed by winit's regular
  `KeyboardInput` text path; on macOS they use the IME preedit/commit path
  above because winit requires IME to be enabled for dead-key composition.
