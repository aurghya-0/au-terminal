<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
    <img alt="au-terminal" src="assets/logo-light.svg" width="320">
  </picture>
</p>

# au-terminal

A fast, correct, cross-platform terminal emulator written in Rust.

`au` targets Windows, Linux and macOS from one codebase: a pure, headless
terminal core, GPU-accelerated rendering through `wgpu`, and our own PTY layer
(ConPTY on Windows, `openpty`/`fork` on Unix). No Electron, no webview, no
platform lock-in.

> **Status:** early development, working toward v0.1. The terminal is usable
> for basic interactive work today; see [Status](#status) for what is done and
> what is still in progress.

## Highlights

- **Headless, pure terminal core** in `au-core`: parser, grid, scrollback,
  reflow, modes and damage tracking with no IO, threads or platform code.
- **Own PTY implementation** in `au-pty`: ConPTY with job objects on Windows,
  `openpty`/`fork`/`exec` with a session leader on Unix. Process trees are
  killed as a unit when a session is dropped.
- **GPU rendering** in `au-render`: `wgpu` (DX12 / Vulkan / Metal), instanced
  quads for backgrounds and decorations, an 8-bit mask glyph atlas plus a
  separate RGBA atlas for color emoji, and row-level damage tracking.
- **Correct text** through `au-text`: system font discovery and shaping via
  `cosmic-text`, measured baselines, per-cluster glyph caching, sRGB-correct
  colors and fractional-scale-aware DPI font sizing.
- **Bounded memory**: bounded PTY channel, fixed scrollback cap (10,000 lines
  by default), fixed-size atlases, no unbounded queues in the UI path.

## Status

Progress against the milestones in [plan.md](plan.md#7-milestones):

| Milestone | Status | Notes |
|---|---|---|
| M0 — Scaffolding | Done | Workspace layout, pinned toolchain, lints, three-OS CI, window opens |
| M1 — PTY plumbing | Done | Own PTY layer, shell detection, bounded reader thread, process-tree cleanup |
| M2 — Terminal core | Mostly done | Parser, grid, scrollback/reflow, SGR, alt screen, wide chars, combining marks, grapheme clustering; remaining: DECRQSS/DCS details |
| M3 — Renderer | In progress | wgpu pipelines, mask/color glyph atlases, damage tracking, DPI scaling, cursor blink, underline styles; atlas eviction via full reset, `--trace` frame timings; offscreen partial redraws deferred (full-frame replay measured at ~59 fps full-screen scroll) |
| M4 — Interaction | Nearly done | `au-input` legacy key encoding, mouse reporting (1000/1002/1003, legacy + SGR), focus and bracketed-paste encoding; scrollback viewport (wheel/keys), selection (drag/double/triple click), copy/paste, OSC 8 hover/Ctrl-click and OSC 52 policy; remaining: manual daily-driver pass on Linux/macOS, kitty keyboard protocol later |
| M5 — Configuration | Done | Validated `au-config` schema, per-OS paths, theme files, CLI flags (`--config`, `--shell`, `--working-dir`, `--log-level`, `--help`, `--version`) wired through app/renderer/PTY; hot reload of theme/font/OSC 52 policy/cursor blink/wheel lines |
| M6 — Platform hardening + tabs | In progress | ConPTY edge cases done (alt-screen resize, exit codes/final output drain, redraw-storm backpressure with tests); IME preedit/commit, dead keys and macOS Option-as-Meta config implemented (CJK manual pass pending); focus reporting (1004) sends focus-in/out and releases held mouse buttons on focus loss; tabs and multiple windows implemented (clickable tab bar, per-tab sessions/scrollback, keyboard shortcuts, event routing by session id; Windows keyboard/visual pass done); X11 clipboard selection implemented (arboard CLIPBOARD/PRIMARY routing for OSC 52 `c`/`p`/`s`, selection release copy-to-primary and middle-click paste when mouse reporting is off; Linux manual pass pending); Wayland fractional scaling implemented (fractional font metrics, scale/surface reconciliation from both scale and resize events, IME cursor invalidation; live Wayland pass pending); embedded window/taskbar icon applied to every window (desktop/bundle icons remain M7 packaging); all M6 implementation items done, live platform/IME passes remain |
| M7 — Quality & distribution | In progress | Conformance baseline recorded in `docs/VT-SUPPORT.md`: esctest2 294 passed / 40 known bugs / 306 failed (documented unsupported families); vttest 2.7 menus 1-4, 6, 8-10 exercised with report exceptions; `cargo-fuzz` parser target clean (28k execs) with nightly CI workflow; remaining: close conformance gaps, benchmarks, release packaging |

## Features

### Terminal core (`au-core`)

- VT parsing on top of `vte`; cursor movement, erase, insert/delete, scroll
  regions, tabs, DEC Special Graphics and background color erase (BCE).
- SGR: 16 colors, 256-color and truecolor (`38;5;n`, `38;2;r;g;b` and colon
  forms), bold, dim, italic, reverse, strikethrough and underline styles
  (single, double, curly, dotted, dashed).
- Alternate screen (mode 47/1047/1049), cursor save/restore, autowrap, origin
  mode, cursor visibility and blink mode.
- Wide (CJK) characters stored as intact pairs, combined into single cells;
  grapheme clustering via `unicode-segmentation` (combining marks, emoji ZWJ
  sequences, flags, skin-tone modifiers, variation selectors) with clusters
  split across pty reads rejoined; reflow of both the primary screen and
  scrollback on resize.
- Cursor position reports and VT102 device-attribute replies are queued and
  forwarded back to the PTY.
- OSC 0/2 window title, OSC 7 working directory, OSC 8 hyperlinks stored per
  cell (with optional `id`, surviving reflow and scrollback) and OSC 52
  clipboard requests decoded into bounded requests for the app.
- Scrollback viewport (history offset, live cursor hidden while scrolled) and
  selection in history coordinates (linear, word and line; wide-glyph aware;
  soft-wrap-aware text extraction; survives scrolling and shifts with
  scrollback eviction).

See [docs/VT-SUPPORT.md](docs/VT-SUPPORT.md) for the full sequence-by-sequence
support matrix. Not yet implemented: kitty keyboard protocol, OSC 10/11 color
queries, splits, image protocols.

### Interaction (`au-app` + `au-input`)

- Legacy key encoding with modifiers and application cursor mode (`DECCKM`),
  mouse reporting (1000/1002/1003, legacy X10 + SGR 1006), focus events
  (1004) and bracketed paste (2004).
- Scrollback browsing with the wheel (when mouse reporting is off),
  `PageUp`/`PageDown`, `Shift`+arrows and `Shift+Home`/`Shift+End`; typing,
  pasting or new output snaps back to the live bottom. The alternate screen
  has no scrollback view.
- Selection: drag (linear), double-click (whitespace-delimited word/URL),
  triple-click (line), `Shift`+click to extend; highlighted via a translucent
  overlay. `Ctrl+Shift+C` / `Cmd+C` / `Ctrl+Insert` copies;
  `Ctrl+Shift+V` / `Cmd+V` / `Shift+Insert` pastes through the bracketed-paste
  encoder. On Linux/X11, releasing a selection publishes it to `PRIMARY`, and
  middle-click pastes `PRIMARY` when mouse reporting is off.
- OSC 8 hyperlinks: hover changes the pointer; `Ctrl`/`Cmd`+click opens
  `http`/`https`/`mailto` URIs through the OS handler (other schemes refused).
- OSC 52 clipboard: denied by default; configure `clipboard.osc52 =
  "allow"` / `"ask"` or pass `--allow-osc52` (payload capped at 256 KiB,
  bounded request queue).
- Tabs and windows: a one-row tab bar above the terminal shows each tab's
  index and title, with the active tab highlighted; clicking a tab switches
  to it. `Ctrl+Shift+T` / `Cmd+T` opens a tab, `Ctrl+Shift+W` / `Cmd+W`
  closes the active tab (closing the last tab closes the window), and
  `Ctrl+Tab` / `Ctrl+Shift+Tab` (also `Ctrl+PageDown`/`PageUp`, or
  `Cmd+Shift+]` / `[`) cycle tabs. `Ctrl+Shift+N` / `Cmd+N` opens a new
  window; each window keeps its own tab bar, sizes and input state. Every tab
  owns an independent shell session, terminal/scrollback and OSC 52 prompt;
  background tabs keep draining output and update their labels/titles, and
  closing the last window exits the event loop and reaps every session.
- Window icon: every window uses the embedded `assets/icon-256.png` icon for
  its titlebar/taskbar where the platform supports window-provided icons
  (Windows and X11; desktop-entry/bundle icons arrive with M7 packaging).
- IME: composition is drawn inline at the cursor with an underline (the IME
  cursor range reversed, normal cursor hidden); committed text is sent as
  UTF-8 input, and the candidate window follows the cursor cell. Dead keys
  compose through the same preedit/commit path where the platform requires
  IME (macOS), and macOS Option-as-Meta is configured with
  `general.option_as_meta`.

### Renderer and text (`au-render`, `au-text`)

- `wgpu` renderer with instanced background/decoration quads, per-row instance
  buffers and two glyph pipelines (alpha-mask and color).
- System font discovery and shaping via `cosmic-text`, with fallback for
  missing glyphs and a per-cluster glyph cache rasterized through `swash`.
- Measured baselines and cell metrics, correct alignment for descenders,
  decorations and wide-character tail cells.
- sRGB-to-linear conversion for sRGB swapchains; authored palette colors are
  specified in sRGB.
 - Row-level damage tracking: only rows changed since the last presented frame
   are reshaped and re-uploaded; selection renders as a translucent background
   overlay, and scrollback scrolling re-renders the visible history rows.
- One text row at the top is reserved for the tab bar: equal-width segments
  show each tab's index and clipped title, the active segment uses the
  selection highlight with bold text, and the bar shares the row/glyph atlas
  and eviction path with terminal rows.
- Full glyph cache eviction: when an atlas fills, both atlases reset and the
  frame rebuilds with fresh allocations (bounded memory, no permanent loss).
- Scale-factor-driven font size, and a 530 ms cursor blink timer in `au-app`.
- `--trace` logs per-frame `draw_us` and `interval_us` timing lines to stderr.

### PTY and process management (`au-pty`)

- `Session::spawn` starts a shell (or any command) attached to a PTY; the
  output reader is moved out with `take_reader()` and drained on a dedicated
  thread into a bounded `crossbeam-channel`.
- Shell detection: on Windows `pwsh.exe` → `powershell.exe` → `cmd.exe`
  (`%ComSpec%`); on Unix `$SHELL` → `/bin/sh`.
- Resize is propagated with `TIOCSWINSZ` on Unix and `ResizePseudoConsole` on
  Windows; dropping the session kills the whole process tree.

## Architecture

```
          +--------------------------------------------------------+
          |                      au (binary)                       |
          +---------------------------+----------------------------+
                                      |
          +---------------------------v----------------------------+
          |                        au-app                          |
          |  winit event loop, windows/tabs, input, PTY drain      |
          |                                                        |
          |  keyboard -> encode -> Session::write_all -> PTY       |
          |                                                        |
          |  PTY -> bounded channel -> au-core::Terminal           |
          +-------------------+--------------------+---------------+
                              | read-only Screen   |
                              v                    v
          +----------------------+        +---------------------+
          |      au-render       | <----> |      au-text        |
          | wgpu quads, atlases  |        | fonts, shaping      |
          +----------------------+        +---------------------+
```

Data flow:

1. Each tab has a PTY reader thread draining shell output into a bounded
   channel and waking the event loop with that tab's session id.
2. The UI thread drains the channel into that tab's `au-core::Terminal`,
   which parses VT sequences and updates its grid (background tabs included).
3. `au-render` reads a read-only `Screen` snapshot; only damaged rows are
   reshaped by `au-text` and re-uploaded to the GPU.
4. Keyboard input is encoded and written back to the PTY.

Dependency direction is one-way:

```
au → au-app → {au-core, au-render, au-input, au-config, au-pty}
au-render → {au-core, au-text}
au-input  → au-core
au-pty    → platform crates only
au-core   → nothing platform-specific
```

Architecture rules (see [agents.md](agents.md) for the full list): `au-core`
stays pure and headlessly testable; platform code lives only in `au-pty` (plus
small marked spots in `au-app`); the UI thread never blocks; renderers own no
terminal semantics; memory is bounded everywhere.

## Workspace layout

| Path | Role |
|---|---|
| `crates/au` | Binary entry point: CLI/bootstrap; starts `au-app` |
| `crates/au-app` | winit event loop, multi-window lifecycle, per-window tabs/tab bar, PTY routing/draining, input/scrollback/selection/clipboard/hyperlink/IME handling, cursor blink, resize/scale sync |
| `crates/au-core` | Pure terminal state: parser, screens, scrollback, viewport, cells, modes, selection, OSC 8 links, OSC 52 requests, damage tracking |
| `crates/au-pty` | PTY and child-process management: Unix and ConPTY backends, shell detection, reader threads |
| `crates/au-render` | `wgpu` renderer: background/decoration/selection quads, glyph atlases, cursor, damage-driven row buffers |
| `crates/au-text` | System fonts, shaping, metrics, glyph cache and rasterization |
| `crates/au-input` | Keyboard, mouse, paste and focus encoding (legacy VT now; kitty keyboard protocol later) |
| `crates/au-config` | TOML configuration schema, defaults, per-OS paths, theme files, validation and `notify`-based file watching |
| `docs/` | [VT support](docs/VT-SUPPORT.md), [platform notes](docs/PLATFORMS.md), [decision log](docs/DECISIONS.md), [manual checklist](docs/DAILY-DRIVER.md) |
| `fuzz/` | cargo-fuzz parser target for `au-core`, run nightly in CI |
| `assets/` | Logo mark and wordmark: `icon.svg`, `logo-light.svg`, `logo-dark.svg`, plus PNG exports; `icon-256.png` is embedded as the window/taskbar icon |
| `plan.md` | Roadmap, architecture and performance targets (source of truth) |

## Getting started

### Prerequisites

- **Rust stable 1.100.1**, pinned in `rust-toolchain.toml` (`rustup` installs
  it automatically).
- **Windows:** MSVC build tools; Windows 10 1809 or newer for ConPTY. Windows
  ARM64 is a first-class target.
- **Linux:** a Vulkan driver and X11/Wayland development headers. CI installs
  `libxkbcommon-dev libwayland-dev libx11-xcb-dev libxcb1-dev libxcursor-dev
  libxrandr-dev libxi-dev`.
- **macOS:** Xcode command line tools.

Cross-compiling to other operating systems also needs a matching linker and
SDK; CI is the authority for Linux and macOS coverage.

### Build and run

```sh
cargo build --workspace
cargo run -p au
```

The binary opens a 960×640 window with a one-row tab bar, starts the
configured or auto-detected shell in the first tab and runs an interactive
session. Useful flags:

```sh
cargo run -p au -- --help                 # all flags and defaults
cargo run -p au -- --config my-au.toml    # explicit config file
cargo run -p au -- --shell /bin/zsh       # override the shell
cargo run -p au -- --working-dir ~/src    # initial working directory
cargo run -p au -- --log-level debug      # error|warn|info|debug|trace
cargo run -p au -- --trace                # per-frame timing lines
cargo run -p au -- --allow-osc52          # allow OSC 52 clipboard access
cargo run -p au -- --version
```

## Testing

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p au-core
```

The terminal core is tested headlessly:

- **Golden fixtures:** every `.vtt` file in `crates/au-core/tests/fixtures/` is
  fed to a fresh `Terminal` and the resulting screen is compared against an
  `insta` snapshot. Fixture files may start with a directive such as
  `#! size=80x24 scrollback=1000`, support `\xNN`, `\e`, `\r`, `\n`, `\t`,
  `\\` escapes and `\R{cols}x{rows}` resizes, and are documented in
  `crates/au-core/tests/fixtures.rs`.
- **Property tests:** `crates/au-core/tests/invariants.rs` feeds arbitrary
  bytes and resize sequences and checks that the terminal never panics and
  that grid invariants hold.
- **Interaction tests:** `crates/au-core/tests/interaction.rs` covers the
  scrollback viewport, selection/copy rules, OSC 8 links and OSC 52 requests;
  `au-app` tests shortcut and URI-policy helpers.
- **PTY integration tests:** `crates/au-pty/tests/shell_roundtrip.rs` spawns
  real shells, gated per platform.

Manual per-OS verification before releases follows
[docs/DAILY-DRIVER.md](docs/DAILY-DRIVER.md).

Regenerate golden snapshots after an intentional VT behavior change:

```sh
INSTA_UPDATE=always cargo test -p au-core
```

PowerShell:

```powershell
$env:INSTA_UPDATE = "always"; cargo test -p au-core
```

CI in [.github/workflows/ci.yml](.github/workflows/ci.yml) runs formatting (on
Linux), clippy with `-D warnings`, tests and a workspace build on
`windows-latest`, `ubuntu-latest` and `macos-latest`.

## Configuration

TOML config lives at:

- Windows: `%APPDATA%\au\config.toml`
- macOS: `~/Library/Application Support/au/config.toml`
- Linux/BSD: `$XDG_CONFIG_HOME/au/config.toml` or `~/.config/au/config.toml`

`--config <path>` overrides the location. A missing default file is fine
(built-in defaults are used); syntax or validation errors are printed with
the file and field name, then defaults are used so the terminal still starts.

```toml
[general]
shell = "pwsh.exe"          # omit to auto-detect
shell_args = ["-NoLogo"]
working_directory = "~"     # leading ~ is expanded
scrollback = 10000          # 0 disables scrollback (max 1,000,000)
 cursor_blink = true
 wheel_scroll_lines = 3      # 1..=100
option_as_meta = "none"     # macOS: "none" | "left" | "right" | "both"

 [font]
family = "Cascadia Mono"    # omit for the system monospace family
size = 16.0                 # 4.0..=128.0 (integer or float)

[clipboard]
osc52 = "deny"              # "deny" | "allow" | "ask"

# Optional theme file (relative paths resolve against the config directory;
# ~ expands to the home directory). Inline [colors] override the theme file.
theme = "themes/dark.toml"

[colors]
foreground = "#d9d9d9"
background = "#171717"
cursor = "#d9d9d9"
selection = "#4073d973"     # #RRGGBB or #RRGGBBAA
red = "#cc3030"
# any of: black red green yellow blue magenta cyan white
#         bright_black bright_red bright_green bright_yellow
#         bright_blue bright_magenta bright_cyan bright_white
```

Precedence is built-in defaults < theme file < inline `[colors]`; missing keys
keep defaults and unknown keys are rejected.

**Hot reload:** editing the config file or its theme file applies theme colors,
font size/family, OSC 52 policy, cursor blinking, wheel-scroll lines and
macOS Option-as-Meta to the running window without restarting. Invalid or
half-written saves log a warning and keep the previous good configuration;
fixing the file applies on the next save. CLI overrides (`--shell`,
`--working-dir`, `--allow-osc52`) keep winning after a reload. Changing
`shell`, `working_directory` or `scrollback` while
running takes effect on the next launch. Creating a missing config directory or
file is picked up (the watcher follows the nearest existing ancestor);
symlinked configs whose target directory is not watched may need a restart.

The 960×640 initial window, 500 ms double/triple-click window and 530 ms blink
phase (blinking itself is toggled by `general.cursor_blink`) remain fixed.

## Documentation

- [plan.md](plan.md) — goals, architecture, milestones and performance targets
- [docs/VT-SUPPORT.md](docs/VT-SUPPORT.md) — supported escape sequences and printing/resize behavior
- [docs/PLATFORMS.md](docs/PLATFORMS.md) — ConPTY, DPI, clipboard/hyperlink quirks and test notes
- [docs/DAILY-DRIVER.md](docs/DAILY-DRIVER.md) — manual daily-driver checklist per OS
- [docs/DECISIONS.md](docs/DECISIONS.md) — implementation-level decision log
- [agents.md](agents.md) — conventions and instructions for coding agents

## Contributing

- Keep changes small and focused; run `cargo fmt`, clippy with `-D warnings`
  and the test suite before submitting.
- Terminal behavior changes need a `.vtt` fixture with a checked-in snapshot.
  New escape sequences or status changes must update
  [docs/VT-SUPPORT.md](docs/VT-SUPPORT.md).
- Record implementation decisions in [docs/DECISIONS.md](docs/DECISIONS.md);
  keep scope and milestones current in [plan.md](plan.md).
- Do not remove platform-specific tests to make another platform green.
- New dependencies must be MIT, Apache-2.0, BSD or ISC licensed; no GPL/AGPL.

## License

Dual-licensed under **MIT OR Apache-2.0**, as declared in the workspace
manifest (`Cargo.toml`).
