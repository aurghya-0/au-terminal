# au-terminal — Project Plan

A fast, correct, cross-platform terminal emulator written in Rust, targeting **Windows, Linux and macOS**.

> `agents.md` describes how to work in this repo. This file is the roadmap and architecture source of truth.

---

## 1. Goals

### Primary goals
- **Native on all three platforms** — one codebase, no Electron/webview, no platform lock-in.
- **Correct terminal emulation** — VT/xterm-compatible behavior that real programs (vim, tmux, htop, ssh, git) can rely on.
- **Fast** — GPU-accelerated rendering, low input latency, high-throughput output with bounded memory.
- **Hackable** — clean crate boundaries, a pure headless core, and a documented config format.

### Non-goals (initially)
- Multiplexing across machines (that's tmux/mosh's job).
- GPU effects (blur, shaders), GUI chrome beyond what a terminal needs.
- Splits/panes in v0.1 (planned later); tabs landed in M6.
- Image protocols (sixel, kitty graphics) before v1.0.

### Success criteria for v0.1
Can be used as a daily-driver terminal for basic work:
spawn a shell on each OS, render text correctly (including wide chars and truecolor), scroll back, resize, select/copy/paste, mouse reporting, and configure via TOML.

---

## 2. High-level architecture

```
┌──────────────────────────────────────────────────────────────────┐
│                            au (bin)                              │
│                     CLI args, logging, bootstrap                 │
└──────────────────────────────┬───────────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────────┐
│                           au-app                                 │
│        winit event loop · window · tabs · input dispatch         │
│                                                                │  │
│   au-input ──keys/mouse──►  au-core Terminal  ◄──bytes── au-pty  │
│   (encode)                     │  (grid/state)        (PTY) ────┼──► shell
│                                │ dirty rows                     │
│                                ▼                                │
│   au-render ◄── snapshot ── au-text (fonts/shaping)              │
│   (wgpu: bg quads + glyph atlas)                                 │
└──────────────────────────────────────────────────────────────────┘
        ▲                                          ▲
   au-config (TOML, themes)                 platform-specific code
                                            lives only in au-pty
```

**Data flow**
1. The child process (shell) writes to the PTY.
2. A dedicated reader thread per terminal drains the PTY into a bounded channel.
3. The UI thread drains the channel each frame, feeds bytes to `au-core`, which parses VT sequences and updates the grid.
4. `au-render` reads a read-only snapshot of dirty rows, shapes/lays out glyphs via `au-text`, and draws with `wgpu`.
5. Keyboard/mouse events are encoded by `au-input` and written back to the PTY.

**Threads**
- UI thread: winit event loop (never blocks).
- One PTY reader thread per terminal session.
- (Later, if needed) a parser worker thread for very high output throughput. Start single-threaded and measure.

---

## 3. Workspace layout

```
au-terminal/
├── Cargo.toml                  # workspace + [workspace.lints]
├── rust-toolchain.toml         # pinned stable toolchain
├── plan.md                     # this file
├── agents.md                   # instructions for coding agents
├── docs/
│   ├── VT-SUPPORT.md           # escape-sequence support matrix
│   ├── PLATFORMS.md            # per-OS notes (ConPTY quirks, IME, Wayland…)
│   ├── DAILY-DRIVER.md         # manual per-OS daily-driver checklist
│   ├── DECISIONS.md            # ADR-style decision log
│   └── audit.md                # whole-repo quality audit (2026-12-26)
├── crates/
│   ├── au/                     # binary crate: CLI, config loading, app bootstrap
│   ├── au-app/                 # winit integration, multi-window/tab management, event dispatch, clipboard/hyperlink/icon adapters
│   ├── au-core/                # PURE terminal state: grid, screens, scrollback, viewport, modes, selection, OSC 8/52
│   ├── au-pty/                 # PTY + child-process management (Unix / ConPTY)
│   ├── au-render/              # wgpu renderer, glyph atlas, damage tracking, selection overlay
│   ├── au-text/                # font discovery, shaping, metrics, fallback
│   ├── au-input/               # key/mouse/paste/focus encoding (legacy VT; kitty later)
│   └── au-config/              # TOML schema, defaults, themes, hot reload
├── fuzz/                       # cargo-fuzz target for the au-core parser
└── .github/workflows/          # CI matrix + nightly parser fuzz run
```

Latest whole-repo audit: [docs/audit.md](docs/audit.md).

**Dependency direction** (enforced in review):

```
au → au-app → {au-core, au-render, au-input, au-config, au-pty}
au-render → {au-core, au-text}
au-input  → au-core
au-pty    → (platform crates only)
au-core   → (no IO, no platform deps, no threads)
```

`au-core` must be usable headlessly (tests, benchmarks, fuzzing) with zero platform dependencies.

---

## 4. Key technical decisions

| Area | Decision | Rationale / alternatives |
|---|---|---|
| Language | Rust, stable toolchain (edition 2024) | MSRV policy: latest stable at release time; pinned in `rust-toolchain.toml`. |
| VT parser | `vte` crate (Paul Williams state machine) driving our own `Perform` implementation | Battle-tested, tiny, no_std-friendly. Alternative: hand-written parser (educational but risky). Revisit only if `vte` limits us. |
| Windowing | `winit` | De facto standard, works on Win32/X11/Wayland/AppKit. Isolated inside `au-app`. |
| Rendering | `wgpu` (DX12 on Windows, Vulkan on Linux, Metal on macOS) | Cross-platform GPU abstraction, Rust-native. CPU fallback (softbuffer) only if we hit hardware gaps. |
| Text shaping | `cosmic-text` (fontdb + swash under the hood) | Handles fallback, clusters, emoji; terminal needs are simpler than a word processor but fallback matters. Isolated inside `au-text`. |
| Fonts | System fonts with per-OS defaults: Windows Cascadia Mono → Consolas, Linux monospace (e.g. DejaVu Sans Mono), macOS SF Mono → Menlo; override in config | No bundled font: smaller binary, no font licensing. `fontdb` handles discovery. |
| PTY | **Own implementation from day one**, behind a `Pty`/`Child` trait in `au-pty` | unix: `openpty` + `fork`/`exec` with `setsid`/`TIOCSCTTY` (`nix`); windows: ConPTY `CreatePseudoConsole` (`windows` crate). No `portable-pty`. Full control over handles, signals and process-tree cleanup. |
| Async model | Threads + bounded channels (`crossbeam-channel`), no async runtime in the UI path | Simplest thing that works; tokio not needed for a terminal. |
| Config | TOML + `serde`, hot reload via `notify` | Human-friendly, Rust-native. |
| Clipboard | `arboard` text clipboard and X11 `PRIMARY` selection (`au-app` adapter) + OSC 52 gated by a policy (`allow` / `deny` / `ask`; M4 default is `deny` with `--allow-osc52`, M5 moves it to config) |
| Error handling | `thiserror` in libraries, `anyhow` at binary edges | Typed errors where they matter, ergonomics where they don't. |
| Logging | `tracing` with a minimal stderr subscriber, `--log-level` / `--trace` | No `println!` in library code. |

All third-party dependencies must be **MIT / Apache-2.0 / BSD / ISC** licensed. No GPL.

---

## 5. Terminal feature scope

### v0.1 (core)
- VT100/ECMA-48 parser basics: CSI, OSC, ESC, DCS (consume), C1.
- Grid: wide chars (`unicode-width`), combining marks, grapheme clusters (`unicode-segmentation`), tabs.
- Cursor movement, scrolling regions (DECSTBM), insert/delete lines and chars.
- SGR: 16/256/truecolor, bold, italic, underline (incl. styles), reverse, strikethrough.
- Alternate screen (`1049`), cursor save/restore, bracketed paste, focus reporting.
- Scrollback ring buffer with configurable cap, reflow on resize.
- Mouse reporting: 1000/1002/1003 with SGR (1006) encoding.
- OSC: title (0/1/2), cwd (7), hyperlinks (8), clipboard (52, policy-gated). Color queries (10/11) remain a documented v0.1 gap in `docs/VT-SUPPORT.md`.
- Selection (linear, word, line) + copy/paste.
- Tabs and multiple windows with per-tab sessions/scrollback; embedded window/taskbar icon.
- Window resize → PTY `TIOCSWINSZ` / `ResizePseudoConsole`.

### v1.0
- Kitty keyboard protocol (`CSI u`) + `modifyOtherKeys`.
- Synchronized output (`DECSET 2026`).
- Shell integration (OSC 133 marks, OSC 7 cwd tracking, command status in UI).
- Themes (bundled + custom), font/ligature configuration.
- Hyperlink safety prompt before opening (basic hover pointer + `Ctrl`/`Cmd`+click launch with scheme allow-list landed in M4).
- Accessibility basics (screen reader output is a stretch goal).

### Later
- Splits/panes, image protocols (sixel, kitty graphics), background transparency/blur,
  ligatures if shaping supports them well, remote daemon mode, plugin hooks.

---

## 6. Platform notes

### Windows
- **ConPTY** (Win10 1809+) is mandatory for modern terminals; no winpty fallback.
- Default shell: PowerShell 7 → Windows PowerShell → `cmd.exe` (detect, don't hardcode).
- Beware: ConPTY reflows on resize, emits redraw-heavy output, and has alt-screen quirks. Test on Win10, Win11, Windows Server.
- Child process trees must be killed with a **job object**, not just the direct child.
- Windows ARM64 is a first-class target (dev machine is ARM64).
- High-DPI: per-monitor DPI awareness.
- Runtime window/taskbar icon is embedded from `assets/icon-256.png`; executable `.ico` resource is M7 packaging.

### Linux
- X11 and Wayland (winit handles both). Wayland clipboard/selection needs care.
- Runtime window icon works under X11; Wayland ignores client window icons (desktop-entry icon is M7 packaging).
- Default shell from `$SHELL`, fallback `/bin/sh`.
- Font discovery via fontdb/`fontconfig` paths; respect `XDG_CONFIG_HOME`.
- Fractional scaling on Wayland is the main rendering risk.

### macOS
- AppKit integration through winit; menu bar basics (Quit, Copy/Paste, New Tab later).
- Default shell from `$SHELL` (`/bin/zsh`); respect `~/.config/au/` and `~/Library/Application Support/au/`.
- Notarization + code signing needed for distribution (Apple Developer account required).
- Option-as-Meta behavior is configured by `general.option_as_meta`.
- Runtime window icon is ignored by AppKit; bundle `.icns` icon is M7 packaging.

---

## 7. Milestones

Each milestone ends with a demoable/verifiable result and a short entry in `docs/DECISIONS.md` if decisions changed.

### M0 — Scaffolding (foundation) ✅ done
- Workspace with the crate skeleton above, `rust-toolchain.toml`, workspace lints.
- CI matrix (fmt, clippy `-D warnings`, test, build on all three OSes).
- Empty window opens via winit on all platforms.
- **Exit:** `cargo run -p au` opens a blank window on Windows, Linux, macOS (CI at least compiles).

### M1 — PTY plumbing ("dumb terminal")
- `au-pty`: our own implementation behind a `Pty`/`Child` trait.
  - Unix: `openpty` + `fork`/`exec` with `setsid`/`TIOCSCTTY`, signal handling (`SIGCHLD`, `SIGWINCH`), `TIOCSWINSZ` resize.
  - Windows: ConPTY (`CreatePseudoConsole`, duplex pipes, `ResizePseudoConsole`), job object for the process tree.
- Shell auto-detection (Windows: PowerShell 7 → Windows PowerShell → `cmd.exe`; Unix: `$SHELL` → fallback).
- Reader thread → bounded channel → UI thread.
- Render raw output as plain monospace text (no VT parsing yet), keystrokes forwarded.
- **Exit:** can run `cargo run` inside `au` (interactively it's ugly, but the shell works), and exiting/closing kills the whole process tree with no leaked handles or fds.

### M2 — Terminal core (headless)
- `vte` parser wired into `au-core`; grid, cursor, SGR, scrollback, alt screen, modes.
- Golden fixture test harness (input bytes → expected grid dump) + proptest invariants.
- **Exit:** fixture suite covering the v0.1 feature list passes; no renderer changes required.

### M3 — Renderer (it becomes a real terminal)
- `au-text`: font discovery, metrics, shaping, fallback.
- `au-render`: wgpu pipeline, instanced background quads, glyph atlas, cursor rendering, damage tracking.
- Truecolor, underline styles, wide chars, emoji fallback.
- **Exit:** `vim`, `htop`, `git log --color` look correct; steady 60 fps while scrolling.

### M4 — Interaction (nearly done; manual checklist pending on Linux/macOS)
- ✅ `au-input`: legacy key encoding + modifiers, mouse reporting (1000/1002/1003,
  legacy + SGR 1006), bracketed paste (2004), focus events (1004).
- ✅ Selection (drag/double/triple click, `Shift`+click extend), copy/paste
  (system clipboard + bracketed paste), scrollback viewport scrolling
  (wheel + keys, snap-to-bottom on input/output). Search remains a stretch goal.
- ✅ OSC 8 hyperlink storage, hover pointer and `Ctrl`/`Cmd`+click launch
  (`http`/`https`/`mailto` only); OSC 52 requests with policy (default deny,
  `--allow-osc52`; config policy in M5).
- **Exit:** daily-driver checklist in `docs/DAILY-DRIVER.md` passes manually on
  each OS (Windows partial pass recorded; Linux/macOS pending).

### M5 — Configuration & polish ✅ done
Three phases:
- ✅ **Phase 1 — Config crate:** `au-config` TOML schema, defaults, per-OS
  config paths, theme-file merging, validation with friendly non-fatal errors,
  unit tests.
- ✅ **Phase 2 — CLI + app wiring:** real CLI (`--help`, `--version`,
  `--config`, `--shell`, `--working-dir`, `--log-level`, keeping `--trace` /
  `--allow-osc52`); config threaded into `au-app`, `au-render`
  (font family/size, theme colors), `au-core` (scrollback cap), `au-pty`
  (shell, args, working dir); OSC 52 policy `allow`/`deny`/`ask`; cursor blink
  and wheel-scroll settings.
- ✅ **Phase 3 — Hot reload, docs & polish:** `notify` watcher on the config
  and theme file directories with quiet-period debouncing and coalesced
  bounded signalling into the event loop; theme/font/OSC 52 policy/cursor
  blink/wheel lines apply live, while shell/working directory/scrollback take
  effect on next launch; docs and ADRs updated (`README.md`,
  `docs/VT-SUPPORT.md`, `docs/PLATFORMS.md`, `docs/DAILY-DRIVER.md`,
  `docs/DECISIONS.md`). Windows config/hot-reload manual pass recorded
  2026-12-25; Linux/macOS manual passes remain pending.
- **Exit:** every documented configurable behavior can be set in TOML or via
  the CLI without rebuilding; startup and reload config errors are friendly
  and non-fatal. Fixed constants (960×640 initial window, 500 ms multi-click
  window, 530 ms blink phase) remain documented in the README.

### M6 — Platform hardening + tabs (implementation complete; manual OS passes pending)
- ✅ ConPTY edge cases: resize during the alternate screen (child sees the
  new size, repaint stays consistent, primary screen restored), signed 32-bit
  exit codes, trailing output drained after closing the pseudoconsole, and
  redraw-storm backpressure with prompt session teardown; tests in
  `au-pty`/`au-app` (`crates/au-app/tests/conpty_edges.rs`).
- ✅ IME support: composition preedit drawn inline at the cursor through an
  `au-render` overlay (grapheme-aware, wraps/clips, IME cursor reversed),
  commit sent as UTF-8 input, candidate window anchored to the cursor cell;
  dead keys compose through IME/commit (macOS) or translated key text
  (Windows/X11); macOS Option-as-Meta configured by
  `general.option_as_meta = "none" | "left" | "right" | "both"` and applied
  live. Manual CJK/dead-key pass remains in `docs/DAILY-DRIVER.md`.
- ✅ Focus reporting: DECSET 1004 `ESC[I` / `ESC[O` wired through `au-app` focus handling; focus loss synthesizes releases for held mouse buttons before focus-out (respecting the active mouse mode and legacy/SGR encoding, rejecting scrollback-only rows) and clears drag/selection/multi-click/IME state. Tests in `au-core` (1004 toggle, alt-screen carry, RIS clear) and `au-app`; live Windows check verified focus in/out and held-button release on focus loss (via WSL pty probe); Linux/macOS manual pass remains in `docs/DAILY-DRIVER.md`.
- ✅ Tabs + multiple windows: `App` keeps app-wide config/clipboard and owns a `WindowState` per `WindowId`; each window owns a `Renderer`, active tab index and one or more `Tab`s. A tab bundles its own terminal, scrollback, shell session and bounded output receiver, pending exit status and OSC 52 prompt; pty output events carry a `SessionId` so background tabs keep draining while another tab is visible. Closing a tab drops its receiver before its session to unblock the reader; closing the last tab closes the window and the last window exits. The renderer reserves one text row for a tab bar with equal-width segments showing index/title, active highlight and bold label, clipped titles and shared atlas eviction; `Renderer::tab_at` maps clicks to tabs. Shortcuts: new/close tab, next/previous tab (keyboard cycle, page keys, macOS bracket chords), new window; clicking a tab switches. Resize/font/scale updates every tab and pty; IME overlay/candidate area and prompts are scoped to the active tab and cleared on switch/prompt. Unit tests cover tab geometry/hit testing, shortcut recognition, tab title precedence, index cycling/close, per-tab drain/EOF; live Windows pass verified tab bar rendering, new/switch/close tabs with preserved independent output, new window, closing the last tab/window and process exit. Tab-bar mouse click and Linux/macOS manual checks remain in `docs/DAILY-DRIVER.md`.
- ✅ X11 clipboard selection: `au-app` wraps arboard's Linux `CLIPBOARD`/`PRIMARY` selections; OSC 52 `p`/`s` write/query `PRIMARY`, `c` stays on `CLIPBOARD` (non-X11 hosts keep the clipboard fallback). Releasing a left-button selection mirrors it to `PRIMARY`; middle-click pastes `PRIMARY` with normal bracketed-paste handling when mouse reporting is off, and remains an application mouse event when reporting is on. Tests cover target routing and gesture gating; Linux/X11 manual pass remains in `docs/DAILY-DRIVER.md`.
- ✅ Wayland fractional scaling: `au-app` consumes winit's fractional scale factors and physical `inner_size`, re-measures fonts at `base * scale` (including exact 125%/150%/175% sizes), syncs the wgpu surface and grid/PTY immediately from both `ScaleFactorChanged` and `Resized`, and invalidates the cached IME cursor rectangle on scale changes. Winit supplies the Wayland `wp_fractional_scale_v1`/`wp_viewport` sizing; glyph atlases are evicted on scale change. Unit tests cover fractional font scaling/clamping and layout invalidation; live Wayland visual pass remains in `docs/DAILY-DRIVER.md`.
- ✅ App icon: `au-app` embeds `assets/icon-256.png`, decodes the 8-bit RGBA PNG once at startup and applies the resulting `winit::window::Icon` to every new window (plus the large taskbar icon on Windows). Decode/format failures warn and leave windows iconless. Unit tests cover PNG decode, RGBA validation and icon construction; a live Windows launch confirmed non-zero small and taskbar icon handles via `WM_GETICON`. Desktop-entry and executable/bundle icons (`.desktop`, `.ico`, `.icns`) belong to M7 packaging.
- **Exit:** bug list from real usage on all three OSes burned down; no known crashes.

### M7 — Quality & distribution (v0.1 release)
- ✅ Parser fuzzing target: `fuzz/fuzz_targets/parser.rs` drives arbitrary
  bytes through random grid sizes (1×1–120×40), scrollback caps, input
  chunking and a mid-run resize, then asserts bounded scrollback and
  in-range cursor state while touching responses, title/cwd, viewport, dump
  and selection snapshots. Local run: 28,236 executions in 25 s (~1,045
  exec/s, peak RSS ~444 MB), no crashes or artifacts. Nightly GitHub Actions
  workflow added (`.github/workflows/fuzz.yml`; not yet observed in CI).
- ✅ Conformance baseline and core compatibility fixes (2026-12-25, ADR 0022):
  fixed ED 3 scrollback-only clear, DECSTR soft reset, DECRQCRA replies, REP,
  ANSI IRM/LNM, xterm 1048 save/restore, DECID, alternate-screen
  47/1047/1049 cursor/clear semantics, origin-mode DSR reports, HPR, DECALN
  margin reset, OSC 0/1/2 window/icon titles and xterm window-op size/title
  reports plus push/pop title pairs. Added unit tests and
  `conformance-editing.vtt` fixture/snapshot. Baseline recorded in
  `docs/VT-SUPPORT.md`: esctest2 (`--expected-terminal=xterm
  --xterm-checksum=334`) 294 passed, 40 known bugs, 306 failed; vttest 2.7
  menus 1–4, 6, 8–10 exercised (DA2/DECREQTPARM report exceptions; menus
  5/7/11/12 not run).
- ✅ Audit fix #1 (2026-12-26): reflow clears the old scrollback before
  re-pushing rewrapped overflow, so resizing no longer duplicates history.
  Added `reflow-scrollback.vtt` fixture/snapshot.
- ✅ Audit fix #2 (2026-12-26): resize reflow preserves pending wrap at the
  right margin (including a trailing space that filled the margin), so the
  next printable character wraps instead of overwriting the last cell. Added
  `reflow-pending-wrap.vtt` and `reflow-pending-wrap-space.vtt`
  fixtures/snapshots.
- ✅ Audit fix #3 (2026-12-26): semicolon truecolor SGR consumes at most its
  own four parameters, so trailing attributes no longer corrupt the color.
  Added `sgr-colors-trailing.vtt` fixture/snapshot.
- ✅ Audit fix #4 (2026-12-26): multi-line `CSI Ps S` moves every row that
  leaves the full screen into scrollback instead of dropping all but the
  first. Added `scroll-up-multi.vtt` fixture/snapshot.
- ✅ Audit fix #5 (2026-12-26): cell grapheme clusters cap stored extra bytes
  at 64, dropping further marks before they can grow memory or joined strings
  without bound. Added `combining-cap.vtt` fixture/snapshot and unit test.
- ✅ Audit fix #6 (2026-12-26): input is fed through a bounded OSC scanner
  that stops passing content beyond the 349,544-byte OSC 52 ceiling, so the
  `vte` parser never buffers oversized or unterminated OSC strings; a
  truncated OSC is ignored instead of dispatched. Added 2 MB unterminated,
  oversized OSC 52 and split-OSC unit tests.
- ✅ Audit fix #7 (2026-12-26): each UI event drains at most 16 queued PTY
  chunks and schedules one follow-up wake when output remains, keeping input,
  redraws and close responsive under a continuous output flood. Added a tab
  drain batch unit test.
- ✅ Audit fix #8 (2026-12-26): PTY input writes go through a bounded queue
  and per-tab writer thread; the UI only enqueues. A cloned input handle
  leaves session resize and child polling unchanged. Added cloned-input
  roundtrip coverage and an input-queue unit test.
- ✅ Audit fix #9 (2026-12-26): standard CSI actions run only without a
  private marker; `? h/l/c`, `! p` and `* y` remain explicitly handled, so
  xterm private probes no longer alter pen or screen state. Added
  `private-csi-ignored.vtt` fixture/snapshot.
- ✅ Audit fix #10 (2026-12-26): `ED 3` clears the selection through
  `set_selection`, marking the screen damaged so stale selection highlights
  are repainted. Added an interaction test.
- ✅ Audit fix #11 (2026-12-26): mouse releases without a matching press are
  ignored before mouse reporting/selection dispatch, so clicking the tab bar
  and releasing over the grid no longer sends an orphan release. Added a
  mouse-transition unit test.
- ✅ Audit fix #12 (2026-12-26): reflow `set_content` now shares tab-stop
  resizing with `Screen::resize`, preserving custom stops and adding default
  stops for newly added columns instead of resetting all stops. Added
  `reflow-tab-stops.vtt` fixture/snapshot.
- ✅ Audit fix #13 (2026-12-26): Unix `Child` clears its PID and caches exit
  status when reaped; `kill` is a no-op after reaping so dropping a session
  cannot signal a reused PID, while live sessions still kill their process
  group. Added a Unix integration test.
- ✅ Audit fix #14 (2026-12-26): `au-text` stops caching `None` glyphs and
  exposes `clear_cache`; renderer atlas eviction now clears the font glyph and
  swash caches too, so long sessions stay bounded. Added a cache unit test.
- ✅ Audit fix #15 (2026-12-26): Unix spawn resolves `PATH` in the parent and
  passes a prebuilt argv array to `execv`, so no `execvp` allocation or lock
  runs after `forkpty`. Added a Unix bare-command test.
- ✅ Audit fix #16 (2026-12-26): added fixtures and tests for every earlier
  audit bug (reflow history, pending wrap, trailing SGR, multi-line scroll-up,
  combining cap, bounded OSC, private CSI, ED 3 damage), exported parser cell
  and OSC bounds, assert them in property tests, and make the fuzz target seed
  long unterminated OSC and combining-mark runs.
- ✅ Audit fix #17 (2026-12-26): removed unused `Selection::is_collapsed`,
  `Scrollback::is_empty`, `au-core::DEFAULT_SCROLLBACK` and the direct
  `fontdb` dependency, and made `open.rs` reuse `au_core::MAX_HYPERLINK_URI`
  with a boundary test.
- ✅ Audit fix #18 (2026-12-26): extracted window/renderer-free dispatch
  decisions into `au-app::dispatch` (bounded drain batches, mouse button state
  and routing, config reload loading/override/prompt policy) and added unit
  tests, leaving the app and window event handlers as thin wiring.
- ✅ Alternate-screen wheel scrolling (2026-12-26, ADR 0024): when mouse
  reporting is off, wheel events on the alternate screen send Up/Down cursor
  keys (respecting application cursor mode) instead of being dropped; the
  primary screen still scrolls scrollback and reporting apps still receive
  wheel events. Added wheel-step and cursor-key unit tests and a live Windows
  alternate-screen key probe.
- ✅ Cross-platform CI cleanup (2026-12-26): fixture loading normalizes
  Windows CRLF checkout line endings, the Unix `au-pty` code has unused
  imports/dead helpers resolved, and session drop no longer blocks on macOS
  ttydrain while a pty master is held by a reader thread, so clippy and tests
  pass on all three CI OSes.
- ◐ Remaining conformance gaps before calling this point complete: close
  feasible unsupported families documented in `docs/VT-SUPPORT.md`
  (left/right margins and margin-aware edits, selective protection and
  rectangular ops, OSC 4/5/10/11/12 colors and SGR reporting,
  DECRQSS/DECRQM/DECREQTPARM/DA2/XTSAVE, other xterm extensions) and perform
  the live/visual vttest review.
- Criterion benchmarks for parser throughput and grid ops; perf targets met.
- Packaging: `cargo-dist` release binaries, Homebrew tap, winget/scoop manifest, `.deb`/`.rpm`/AUR via cargo-deb/cargo-rpm; platform icon assets (Windows `.ico` resource, macOS `.icns` bundle, Linux `.desktop` icons) derived from `assets/icon.svg`/`icon-256.png`.
- **Exit:** signed release artifacts for Windows (x64/arm64), Linux (x64/arm64), macOS (x64/arm64) published from CI.

---

## 8. Testing & quality strategy

- **Unit tests** per module (grid ops, parser actions, key encoding, config parsing).
- **Golden fixture tests** in `au-core`: `input bytes → expected grid snapshot` (insta snapshots, regenerate with `UPDATE_SNAPSHOTS=1`).
- **Property tests** (`proptest`): arbitrary byte streams never panic; grid invariants (row width constant, wide-char pairs, scrollback cap respected).
- **Fuzzing** (`cargo-fuzz`): `fuzz/` crate has a `parser` target covering random grids, chunking, scrollback caps, resize and read-only snapshot invariants; `.github/workflows/fuzz.yml` runs it nightly with a 300 s budget.
- **Conformance**: local esctest2/vttest baselines run through an 80×24 PTY harness and are recorded in `docs/VT-SUPPORT.md`; live visual review in a desktop session remains a manual release check.
- **Integration tests**: spawn real shells (`cmd.exe`, `sh`, `zsh`) in `au-pty` and assert round-trip output; `#[cfg]`-gated per OS.
- **Renderer tests**: atlas/layout math unit-tested on CPU; optional GPU golden-image tests on CI with a software adapter (lavapipe).
- **Manual checklist** per OS (`docs/DAILY-DRIVER.md`) for input/IME/clipboard/DPI before each release.

---

## 9. Performance targets

| Metric | Target |
|---|---|
| Time to first frame | < 100 ms (excluding shell startup) |
| Keystroke → visible echo | < 16 ms (local echo) |
| Output throughput | ≥ 100 MB/s consumed (`yes`, `cat bigfile`) without unbounded memory |
| Frame time | < 8 ms at 1080p full-screen scroll on integrated GPU |
| Memory | Scrollback capped (default 10k lines), total idle < 100 MB |
| Resize | < 50 ms for 10k scrollback reflow |

Measurement: `criterion` benchmarks + a `--trace` mode logging frame timings.

---

## 10. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Bugs in our own PTY layer (fd/handle leaks, races, zombie processes) | High | Keep `au-pty` small with a narrow trait; RAII wrappers for fds/handles/job objects; integration tests spawning real shells per OS; close/kill stress tests. |
| ConPTY quirks on Windows | High | Early M1/M3 testing on real Windows; document quirks in `docs/PLATFORMS.md`; job objects for cleanup. |
| IME support complexity | Medium | Implemented in M6 with a renderer preedit overlay isolated in `au-app`; validate with real CJK IME per OS. |
| `winit`/`wgpu` API churn | Medium | Pin versions; isolate in `au-app`/`au-render`; upgrade deliberately, not incidentally. |
| Wide-char / grapheme width mismatches | Medium | Follow xterm/wezterm conventions; config override for width mode; fixture tests with CJK + emoji. |
| Wayland fractional scaling & clipboard | Medium | Implemented (fractional scale sync, X11 primary selection); validate on real Wayland/X11 sessions; fall back to X11 via `WINIT_UNIX_BACKEND` if needed. |
| Font fallback/shaping performance on first frame | Low–Medium | Cache shaped glyphs; measure cold start in CI benchmark. |
| macOS signing/notarization | Medium | Get Apple Developer account before M7; set up CI secrets early. |
| Scope creep (tabs, splits, images) | High | Strict milestone gates: v0.1 = M0–M7 only. |

---

## 11. Decisions log

All resolved:
1. **Parser**: `vte` crate.
2. **Rendering**: `wgpu`.
3. **PTY**: own implementation from day one (no `portable-pty`).
4. **Windows default shell**: auto-detect (PowerShell 7 → Windows PowerShell → `cmd.exe`).
5. **Tabs/splits**: tabs and multiple windows landed in M6 (v0.1); splits remain later.
6. **Image protocols**: none before v1.0; sixel/kitty graphics later.
7. **Name/branding**: project `au-terminal`, binary `au`.
8. **License**: MIT OR Apache-2.0.
9. **Fonts**: system fonts with per-OS defaults; user override via config.
10. **App icon**: embed `assets/icon-256.png` with `png` and attach it as each window's `winit` icon (plus Windows taskbar icon); packaging icon formats (`.ico`, `.icns`, `.desktop`) remain M7 work.
11. **Conformance/fuzzing**: `cargo-fuzz` parser target + nightly workflow (ADR 0022); esctest2/vttest baselines are recorded with documented exceptions in `docs/VT-SUPPORT.md` rather than claiming full xterm/VT420 conformance.

---

## 12. Prior art & references

- **Alacritty** (Rust, GPU, minimal) — grid model, reflow discussions, vte usage.
- **WezTerm** (Rust) — `portable-pty`, ConPTY handling, font shaping, multiplexing design.
- **kitty / Ghostty** (C/Zig) — performance tricks, kitty keyboard protocol, graphics protocols.
- **xterm ctlseqs**: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
- **ECMA-48** / VT100 user guide (vt100.net) for parser semantics.
- **suites**: `vttest`, `esctest2`.
