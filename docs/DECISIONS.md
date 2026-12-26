# Decisions

ADR-style log for decisions made while building. `plan.md` §11 records the
project-level decisions; this file records the implementation-level ones.

---

## 0001: PTY layer exposes a split `Session`

**Date:** 2026-12-23 · **Milestone:** M1

**Context:** The UI thread needs to write input and resize the pty, while a
reader thread blocks on output, and a third concern observes the child
process. Handing out one combined handle would force locking or unsafe
sharing.

**Decision:** `au-pty` exposes `Session`, from which `take_reader()` moves the
output side out, plus `write_all`/`resize` on the session and a `child()`
accessor. `spawn_reader_notifying` drains the reader into a bounded
`crossbeam-channel` and calls a notify closure after each chunk, so the UI
event loop can be woken without an unbounded event queue.

**Why:**
- One owner per handle: no shared mutable state, no locks in the UI path.
- Bounded channel gives natural backpressure: when the UI falls behind, the
  pty blocks instead of memory growing.
- The notify hook keeps `au-app` free of pty threading details.

**Alternatives:** a single `Pty` with `&mut self` for everything (forces the
reader thread to lock the writer); unbounded channel (violates the bounded
memory rule); async IO (rejected by plan §4).

**Consequences:** `Session::drop` kills a live process tree before handles
close. On Windows the tree is a kill-on-close job object; on Unix the child is
a session leader and gets a group SIGKILL. Reaping a Unix child clears its
stored PID, so a later drop never signals a reused process.

---

## 0002: Shell detection is data, not policy

**Date:** 2026-12-23 · **Milestone:** M1

**Decision:** `default_shell()` returns a plain `ShellCommand { program,
args, cwd }` struct. Windows prefers `pwsh.exe` → `powershell.exe` →
`%ComSpec%`; Unix uses `$SHELL` → `/bin/sh`.

**Why:** Config (M5) will override the shell; keeping detection as a pure
function that produces data makes that a one-line substitution and keeps the
spawn path testable with arbitrary commands.

---

## 0003: Renderer owns text rasterization; core owns semantics

**Date:** 2026-12-23 · **Milestone:** M3 (first slice)

**Context:** `au-render` needs shaped glyphs, and `au-text` needs a font
database; the terminal core must stay pure.

**Decision:**
- `au-text` wraps cosmic-text: system font discovery, monospace cell metrics
  measured from the real font, and per-cluster glyph caching (rasterized via
  swash to 8-bit alpha).
- `au-render` owns the `FontSystem`, packs glyph coverage into one 2048² R8
  atlas (shelf allocator, no eviction yet), and draws two instanced pipelines
  (solid quads, then textured glyphs). It takes a `wgpu::SurfaceTarget`, not a
  `winit` type, so `winit` stays confined to `au-app`.
- `au-app` feeds the pty into `au-core` and hands `Terminal::screen()` to the
  renderer; the temporary softbuffer view is gone.

**First-slice limits (tracked as M3 work):** whole-screen redraw every frame
(no damage tracking), no atlas eviction, fixed font size with no DPI scaling,
no ligatures, no color emoji, no blink. Damage tracking and DPI scaling were
added in [0004](#0004-row-level-damage-tracking-and-scale-factor-driven-font-size).

**Why:** Keeps the dependency direction intact (`au-render → {au-core,
au-text}`), and the glyph cache means the expensive shaping path runs once per
distinct cluster.

**Alternatives:** shaping whole rows per frame (rejected: cache misses on
every scroll); rasterizing with swash directly and skipping cosmic-text
(rejected: loses fallback and complex-script shaping).

---

## 0004: Row-level damage tracking and scale-factor-driven font size

**Date:** 2026-12-25 · **Milestone:** M3

**Context:** The first slice rebuilt every row's instance buffers on every
frame, and a DPI change only reconfigured the swapchain: the font size stayed
at 16 physical pixels, so text shrank relative to the window when moving to a
scaled display.

**Decision:**
- `au-core::Screen` owns a per-row damage bitset plus a full-damage flag.
  Every grid mutation (writes, combining marks, erase/insert/delete, scrolls,
  cursor movement, cursor visibility/blink mode toggles, alternate-screen
  switches, resize) marks the affected rows; full damage means every row is
  reported by `Damage::changed_rows()`. `Terminal::clear_damage()` resets the
  active screen only after the renderer reports a presented frame.
- `au-render` keeps per-row vertex buffers. A frame rebuilds and uploads only
  the rows in `Screen::damage().changed_rows()`; a layout change (surface
  size, grid dimensions, cell metrics) or full damage rebuilds all rows.
- Every frame still clears and replays the cached per-row buffers. Swapchain
  contents are not guaranteed to survive between frames, so a true partial
  GPU redraw would need an offscreen cached frame plus damage-rect blending;
  that is deferred until profiling shows row rebuilds or full replay matter.
  Because the cursor is drawn as a foreground/background swap, cursor moves
  damage both the old and new cursor rows (coarser than per-cell damage).
- DPI: the base font size is `au_text::DEFAULT_FONT_SIZE` (16 logical px)
  multiplied by the window's scale factor. `au-app` passes
  `window.scale_factor()` to `Renderer::new` and handles
  `WindowEvent::ScaleFactorChanged`; `Renderer::set_scale_factor` clamps the
  factor to `0.25..=8.0`, re-measures the cell at the new physical font size
  (`FontSystem::set_size` also clears the glyph cache and swash cache),
  resets the atlas shelf and glyph caches, drops the per-row buffers, and
  `au-app` re-syncs the terminal/PTY grid (reflow) after both
  `ScaleFactorChanged` and `Resized`.

**Why:** Row damage avoids re-shaping, re-rasterizing and re-uploading
unchanged rows while keeping the renderer independent of swapchain history.
Deriving the font size from the scale factor keeps glyphs sharp at native
resolution on every monitor instead of scaling a fixed-size bitmap.

**Alternatives:** per-cell damage regions with scissored redraws (rejected for
now: swapchain contents cannot be assumed preserved, and per-row buffers are
simpler to test); pre-scaling the framebuffer with a render-target scale
(rejected: blurry text); letting the platform scale the window content
(rejected: loses sharpness).

**Consequences / limits:** the atlas still never evicts, and re-scaling resets
its allocator without clearing the texture (old texels become unreferenced
garbage); damage is row-granular; cursor blink still needs a timer in
`au-app`.

---

## 0005: Glyphs align to the measured baseline; colors are linearised for sRGB swapchains

**Date:** 2026-12-25 · **Milestone:** M3

**Context:** The first live screenshot showed scrambled, clipped glyphs on a
grey background. Two independent bugs:
- `au-text` rasterized with `LayoutGlyph::physical((0, 0))` instead of passing
  `run.line_y` as the vertical offset, and added swash's `placement.top`
  (which is measured *upward* from the baseline) instead of subtracting it.
  Every glyph was therefore drawn near the bottom of the cell and clipped.
  Cell height was also just the font size, leaving no room for descenders.
- Palette and default colors were authored as sRGB values but written
  unchanged to an sRGB swapchain, which treats shader/clear values as linear:
  the near-black background became mid grey.

**Decision:**
- `au-text` measures the cell at `1.25 × font_size` (rounded up) so ascenders
  and descenders fit, and positions glyph bitmaps at
  `physical.x + placement.left` / `physical.y - placement.top` using the
  layout run's baseline.
- `au-render` prefers `Bgra8UnormSrgb`/`Rgba8UnormSrgb` surface formats and
  converts authored sRGB colors (defaults, 256-color palette, 24-bit RGB,
  clear color) to linear light with the sRGB transfer function before they
  reach shaders or `LoadOp::Clear`. If a surface offers only non-sRGB formats,
  values pass through as authored and blending happens in display space.
- Unit tests assert capital glyph bottoms sit on the measured baseline inside
  the cell, descenders stay in the cell, the sRGB transfer function and format
  preference are correct.

**Why:** Correct baseline alignment and cell leading are prerequisites for any
terminal UI screenshot; handling color space explicitly avoids dark/light
mismatches and keeps glyph antialiasing linear where the surface supports it.

**Alternatives:** choosing a non-sRGB swapchain and keeping sRGB values
(rejected: blend math then runs in encoded space; sRGB formats are widely
supported); aligning glyphs by `baseline - placement.top` alone without calling
`physical` (rejected: ignores per-glyph hinted vertical offsets and combining
mark offsets).

---

## 0006: Decorations are quads, color glyphs get a second atlas, cursor blink lives in `au-app`

**Date:** 2026-12-25 · **Milestone:** M3

**Context:** Closing out M3 rendering: SGR strikethrough and underline variants
were unrendered, emoji dropped their color (only alpha was kept), the cursor
never blinked despite `DECSET 12`, and the right half of wide characters lost
its background and decorations.

**Decision:**
- `au-core` stores an `Underline` enum (`None`/`Single`/`Double`/`Curly`/
  `Dotted`/`Dashed`) parsed from `SGR 4:x` subparameters; `21` stays bold-off.
  Fixture dumps print style-specific names (`underline-double`, …).
- `au-render` draws strikethrough and every underline style from solid quads
  in the existing background instance list: bars for single/double, runs of
  short segments for dotted/dashed, and an alternating-height stepped wave
  for curly (axis-aligned quads cannot make true diagonals). Decoration
  position uses the font's measured baseline from `au-text`. Wide-character
  tail cells paint their background and decorations (same pen as the leading
  cell) but not a glyph.
- Color glyphs (swash `Content::Color`) keep their RGBA bytes and are packed
  into a second 2048² `Rgba8Unorm` atlas with its own pipeline/shader
  (`color_glyph.wgsl`) and per-row instance buffer; straight-alpha output
  composites with the existing alpha blend. Mask glyphs stay in the R8 atlas,
  so only emoji pay the 4× memory.
- Cursor blink is presentation state owned by `au-app`: a 530 ms `WaitUntil`
  timer in `about_to_wait`, reset to the visible phase on key input or pty
  output. `Renderer::draw(screen, cursor_visible)` takes the effective cursor
  visibility and remembers the last presented cursor position, so a blink or
  visibility toggle rebuilds only the cursor's row(s) even though the grid's
  damage is clear.

**Why:** Keeps terminal semantics in `au-core` (underline style is cell state),
keeps color-space/glyph-format decisions in `au-render`, and avoids waking the
event loop for blink when cursor blinking or visibility is off.

**Alternatives:** modeling underline variants only in the renderer (rejected:
fixtures could not verify style state); a single RGBA atlas for all glyphs
(rejected: 4× atlas memory for the common mask glyphs); true diagonal curly
segments (needs rotated quads or a shader, deferred — the stepped version is
distinguishable at normal sizes).

---

## 0007: Atlas eviction by full reset; `--trace` frame timings; full-frame replay kept

**Date:** 2026-12-25 · **Milestone:** M3

**Context:** Both glyph atlases (R8 mask, RGBA color) used a shelf allocator
that never evicted: once full, new glyphs stopped rendering for the rest of
the process. Separately, M3 requires steady 60 fps while scrolling, and the
renderer still clears and replays every row's cached buffers each frame
(swapchain contents are not preserved, so a true partial GPU redraw would
need an offscreen target and damage-rect blending).

**Decision:**

- **Atlas eviction = reset.** When either atlas fails to allocate during a
  frame, `Renderer::draw` evicts both atlases (shelf reset, pending uploads
  dropped, glyph lookup caches cleared) and rebuilds *all* rows in the same
  frame with fresh allocations. A second overflow in that frame (the working
  set exceeds a whole atlas) logs a warning and lets the unallocated glyphs
  drop for that frame. No per-glyph LRU or page table: the whole atlas is a
  cache, and rebuilding from `FontSystem`'s glyph cache is cheap. `Shelf`
  also rejects glyphs larger than `ATLAS_SIZE` up front.
- **Frame timing via `--trace`.** `au --trace` installs a tiny stderr
  `tracing` subscriber (in the binary; no `tracing-subscriber` dependency).
  Each presented frame logs `frame`, `draw_us` (whole `Renderer::draw` call,
  including swapchain acquisition) and `interval_us` since the previous
  frame. Logging is gated behind `Options::trace` so normal runs pay one
  branch per frame.
- **Benchmark and result.** Release build, 599 frames, each feeding 36 lines
  of 256-color text into a 32-row 960×640 logical window at 125% scaling, so
  every row is damaged every frame (worst-case full-screen scroll):
  average interval 16.9 ms ≈ **59.2 fps**, p50 interval 16.7 ms, p95 34.4 ms;
  `draw_us` average 10.4 ms, p50 12.4 ms, p95 16.1 ms (includes blocking on
  swapchain acquisition under Fifo presentation). Full-screen scrolling meets
  the 60 fps target on the development machine (Windows ARM64, DX12) with
  full-frame replay.

**Why:** Reset-on-overflow is bounded, allocation-free in steady state, has
no per-glyph bookkeeping, and cannot produce stale atlas references because
the full-row rebuild happens in the same frame. The measurement shows the
current replay path is not the bottleneck (it sits behind vsync), so the
added complexity of an offscreen frame plus damage-rect composite is not
justified yet.

**Alternatives:** LRU/shelf-per-glyph eviction (more state and still needs a
full-row rebuild when entries change); multiple atlas pages with a texture
array and per-glyph layer index (2–4× memory and shader/pipeline changes);
offscreen render target copied to the swapchain with damage scissors (deferred
until profiling shows row rebuild or replay time mattering on slower GPUs or
at larger resolutions).

---

## 0008: Grapheme clusters are segmented in the terminal core

**Date:** 2026-12-25 · **Milestone:** M2/M3

**Context:** The core previously wrote one cell per Unicode scalar value and
only folded zero-width marks into the preceding cell. ZWJ emoji sequences,
flags, skin-tone modifiers and variation selectors therefore split across
several cells (and wide emoji sequences produced bogus tails). Rendering
already shapes `cell.ch + cell.extra` as one run, so the terminal state model
was the missing piece.

**Decision:**
- `au-core` depends on `unicode-segmentation` (MIT/Apache-2.0) and `Terminal`
  buffers printable characters into a reusable `pending` string (flushed
  before any control/escape/OSC/DCS action and at the end of `advance`, capped
  at 256 bytes). `Perform::print` translates each character through the
  active DEC charset immediately, then the buffer is split into extended
  grapheme clusters and handed to `Screen::put_cluster`.
- `Cell` gains a `width: u8` column count (0/1/2) computed with
  `unicode_width::UnicodeWidthStr::width` on the full cluster, which handles
  emoji presentation selectors, modifiers and ZWJ sequences. Wide-pair
  checks, reflow and the proptest invariants use this stored width instead of
  `char::width()`.
- Clusters split across reads are rejoined by `Screen::try_extend_previous`:
  zero-width clusters and clusters starting with a joiner, regional
  indicator or skin-tone modifier are tested against the previous cell's
  full cluster (`prev + text` is a single grapheme). Same-width joins append
  to the previous cell; a 1→2 width join (e.g. `❤` then `FE0F`, or a split
  flag) widens the previous cell into a proper wide pair when the cursor is
  right after it. Combining marks after the last column attach to the cell
  at the margin (`wrap_pending` handling).
- Fixtures and unit tests cover ZWJ families, flags, skin tones, variation
  selectors, combining marks and cross-read splits; `VT-SUPPORT.md` marks
  grapheme clustering supported (color emoji still rendered via the RGBA
  atlas; multi-glyph clusters render their primary shaped glyph).

**Why:** Grapheme boundaries are terminal semantics: cell count, cursor
advance, selection (M4) and copy should all agree on one cluster per cell.
Keeping the base+`extra` cell shape and computing widths in the core avoids
touching renderer interfaces while fixing width decisions everywhere.

**Alternatives:** clustering only in `au-text` (rejected: core cell count and
cursor/selection would disagree); delaying writes until a timer (rejected:
output must be visible synchronously after `advance`).

---

## 0009: `au-input` owns input encoding; legacy VT first

**Date:** 2026-12-26 · **Milestone:** M4 (first slice)

**Context:** M1's key encoder lived in `au-app` and only covered basic keys.
M4 needs full legacy key encoding with modifiers and application cursor mode,
mouse reporting (1000/1002/1003 with legacy bytes or SGR 1006), bracketed
paste and focus events. `au-input` was a placeholder and its architecture
rule is `au-input → au-core`.

**Decision:**
- `au-input` defines platform-neutral `Key`/`NamedKey`/`Modifiers`/`KeyModes`
  and `encode_key`, plus `MouseEvent`/`MouseButton`/`MouseAction` and
  `encode_mouse`, `encode_paste`, `encode_focus`. Encoding appends to a
  caller-provided `Vec<u8>` (no per-event allocation except small CSI
  formatting paths) and returns whether bytes were produced. It depends only
  on `au-core` for `Modes`.
- Legacy key details: arrows/Home/End use `ESC O` in application cursor mode
  and `ESC [` otherwise; modified keys use `CSI 1;mod letter`; F1–F4 use SS3
  `P..S` (or `CSI 1;mod P..S`), F5–F12 use `CSI n ~`; Alt prefixes `ESC`;
  Ctrl maps printable characters to control codes; Super shortcuts are left
  to the OS.
- Mouse encoding follows xterm: SGR (`CSI < Cb; Cx; Cy M/m`) uses 1-based
  cell coordinates and preserves button identity on release; legacy sends
  `CSI M` plus three bytes offset by 32 (coordinates clamped to a byte).
  Mode filtering happens in the encoder. `au-app` maps winit pointer events
  to cells using `Renderer::cell_size`, tracks held buttons for drag motion,
  and reports wheels as `WheelUp`/`WheelDown`.
- `au-app/src/input.rs` is now only a winit-to-`au-input` adapter; app
  pointer/mouse/focus handling forwards encoded bytes when the terminal has
  reporting enabled.
- Scope limits for this slice: keyboard paste into selection/clipboard, kitty
  keyboard protocol and wheel-based scrollback (when mouse reporting is off)
  are still to come.

**Why:** Keeping encoding in a pure crate makes the full legacy matrix
unit-testable without windows or a PTY and keeps `winit` types confined to
`au-app`. App cursor mode is read from `au-core`'s `Modes` at event time.

**Alternatives:** calling winit key types directly from `au-input` (rejected:
platform crate would leak into a pure library); encoding mouse events in
`au-app` (rejected: harder to test and duplicates `Modes` knowledge).

---

## 0010: Scrollback viewport and selection live in the core

**Date:** 2026-12-26 · **Milestone:** M4 (second slice)

**Context:** The renderer read the active `Screen` directly, scrollback lived
in `Terminal`, and there was no way to display history or selected text. M4
needs scrollback browsing, linear/word/line selection with copy, and a visual
highlight, while keeping the renderer read-only and the core headlessly
testable.

**Decision:**
- `Terminal` owns `scroll_offset` (lines back from the live bottom, clamped to
  the scrollback on the primary screen and forced to 0 on the alternate
  screen) and `selection: Option<Selection>` in history coordinates (row 0 is
  the oldest scrollback line, screen rows follow). `Selection` stores the
  click origin, drag head and kind (`Linear`/`Word`/`Line`); word bounds are
  whitespace-delimited and resolved dynamically so dragging extends by word or
  line.
- `Terminal::viewport()` returns a read-only `Viewport` snapshot: `cell(row,
  col)` maps visible rows through the scroll offset and returns a blank cell
  out of range, `cursor()` is hidden while scrolled back, `damage()` delegates
  to the active screen, `selection_span(row)` resolves the highlight columns,
  and `hyperlink(row, col)` exposes OSC 8 links. `au-render` now draws from
  `&Terminal` via `Viewport`; the cursor-blink `last_cursor` logic is
  unchanged.
- Selection highlights are a translucent sRGB background quad composited over
  each selected cell in the existing background pipeline. Scrolling, selection
  changes and link/selection clears mark the active screen fully damaged so
  the renderer rebuilds rows in the same frame. Selection is cleared on
  resize/reflow, alternate-screen switches, `ED 3` and `RIS`. Scrollback
  eviction decrements selection rows and clears the selection if its start
  line was evicted; selection text trims trailing spaces per line and joins
  soft-wrapped rows without a newline; selecting either half of a wide glyph
  widens the range to the whole pair.
- Output (`Terminal::advance` with non-empty bytes) snaps the view to the
  bottom. `au-app` also snaps on user input (`write_input`), but not on focus
  or query replies. Wheel events scroll history only while mouse reporting is
  off; `PageUp`/`PageDown` scroll a page, `Shift`+arrows one line and
  `Shift+Home`/`Shift+End` jump to the ends when the primary screen is active.
  Mouse reporting consumes wheel/keys as before.

**Why:** History row coordinates keep a selection attached to the same cells
while scrolling or as new lines arrive, and keep viewport/selection logic in
one pure crate with unit tests. Full-screen row rebuild on scroll/selection
matches the existing replay path (measured ~59 fps worst-case full-screen
scroll) and is simpler than per-row selection damage.

**Alternatives:** storing viewport offset/selection in `au-app` (rejected:
renderer would need scrollback access and core behavior would be untestable
without a window); incremental per-row selection damage (deferred; extra
bookkeeping with little gain on the current swapchain replay path); selecting
on click while an app uses mouse reporting (deferred; needs a platform
override modifier such as Shift).

---

## 0011: Clipboard policy, OSC 8 storage and hyperlink launching

**Date:** 2026-12-26 · **Milestone:** M4 (second slice)

**Context:** Copy/paste needs a system clipboard (`arboard`; winit 0.30 has no
clipboard API), OSC 52 must be policy-gated so untrusted output cannot read or
replace the clipboard, and OSC 8 links need per-cell storage, hover feedback
and an OS launcher.

**Decision:**
- `Cell` carries an optional shared `Link = Rc<Hyperlink>` (`uri` + optional
  `id`) copied from the pen. OSC 8 with an empty URI closes the link; SGR
  resets preserve it; the link travels with cells through reflow and
  scrollback. URI length is capped at 2048 bytes and `id` at 256 bytes.
  `Screen::dump` reports linked cells for fixtures (`osc8-hyperlink.vtt`).
- OSC 52 is decoded in `au-core` (own base64 decoder, 256 KiB decoded / ~341
  KiB base64 cap, at most 64 pending requests, `c`/`p`/`s` target parsed) into
  `ClipboardRequest::{Set, Query}`. `au-app` drains requests each output frame
  and applies `Options::allow_osc52` (default **deny**; `--allow-osc52`
  enables; M5 config will add allow/deny/ask). Query replies are encoded back
  through `Terminal::clipboard_response` as `OSC 52 ; c ; base64 ST`. All
  targets currently map to the system clipboard; X11 primary/select is M6.
- `au-app` wraps `arboard` lazily (text only; `default-features = false` drops
  image support) and treats clipboard errors as empty/logged, never fatal.
  Shortcuts are recognized before `au-input`: `Ctrl+Shift+C` / `Cmd+C` /
  `Ctrl+Insert` copy the selection; `Ctrl+Shift+V` / `Cmd+V` / `Shift+Insert`
  paste through `au_input::encode_paste` so mode 2004 is respected.
- Hyperlinks: hovering changes the cursor to a pointer when the cell under the
  pointer has a link; `Ctrl`/`Cmd`+click launches `http`, `https` and `mailto`
  URIs only. Launching is isolated in `au-app/src/open.rs`: `rundll32
  url.dll,FileProtocolHandler` on Windows (no `cmd.exe` shell parsing), `open`
  on macOS, `xdg-open` elsewhere; the launcher is spawned and reaped on a
  helper thread so the UI loop never blocks and Unix gets no zombies. URI
  validation rejects control/whitespace/quote characters. There is no
  confirmation prompt yet.

**Why:** Clipboard and process launching are IO and stay at the app edge,
while OSC parsing/decoding/link attachment remain pure and headlessly
testable. Default-deny OSC 52 is the safe default for terminal output.

**Alternatives:** calling `arboard` from `au-core` (rejected: breaks the pure
core rule); using `cmd /C start` on Windows (rejected: cmd metacharacter
injection risk; `rundll32` invokes ShellExecute directly); adding the `base64`
crate (rejected: a small strict decoder/encoder is enough and keeps the core
dependency list unchanged); launching hyperlinks on plain click (rejected:
conflicts with focus clicks and drag selection; modifier click is the common
terminal convention).


---

## 0012: Configuration schema, precedence and validation

**Date:** 2026-12-25 · **Milestone:** M5 (phase 1)

**Context:** M5 needs a TOML schema that covers the currently hardcoded
behavior (shell, scrollback, font, colors, OSC 52 policy), loads from
per-platform paths, supports theme files, and reports mistakes without
crashing. Hot reload and wiring into the app come in later phases.

**Decision:**
- `au-config` exposes validated `Config { general, font, colors, clipboard }`
  types plus raw serde structs (`deny_unknown_fields`) for parsing. Missing
  keys take documented defaults; unknown keys, wrong types and invalid values
  are rejected with field names (e.g. `colors.foreground`), file origin and
  line/column for TOML syntax errors. `ConfigError` is non-fatal at the app
  edge.
- Precedence: built-in defaults < theme file (`theme = "..."`, relative to
  the config file directory, `~` expanded) < inline `[colors]` overrides.
  Theme files use the same color keys as `[colors]` without the table header
  and may be partial.
- Colors are `#RRGGBB` / `#RRGGBBAA` strings parsed to 8-bit sRGB `Color`
  values; defaults match the renderer's current palette (converted to
  per-channel bytes), with a translucent selection color.
- Validation bounds: `scrollback` ≤ 1,000,000 lines (0 disables history),
  `wheel_scroll_lines` in 1..=100, `font.size` finite in 4.0..=128.0,
  non-empty `shell`/`working_directory`/`font.family`. Font size accepts TOML
  integers and floats.
- Paths: Windows `%APPDATA%\au`, macOS `~/Library/Application Support/au`,
  Linux/BSD `$XDG_CONFIG_HOME/au` or `~/.config/au`, each with
  `config.toml`; `--config` will override in phase 2. A missing default file
  yields defaults; a missing explicit file is an error.
- M5 is split into three phases: config crate (this ADR), CLI + app wiring,
  then hot reload/docs.

**Why:** Separate raw and validated types keep serde errors close to the
schema while producing friendly field-level errors; deny-unknown-fields
catches typos instead of silently ignoring them. Keeping phase 1 free of app
dependencies makes it fully unit-testable and lets phase 2 swap hardcoded
values one at a time.

**Alternatives:** Deserializing straight into `Config` (rejected: color
strings and ranges need custom validation with field context); merging a
theme at runtime in the renderer (rejected: config precedence belongs in one
tested place); pulling in the `config` crate (rejected: brings unneeded
layering/format support and a larger dependency tree).

---

## 0013: Wiring configuration through CLI, app, renderer and PTY

**Date:** 2026-12-25 · **Milestone:** M5 (phase 2)

**Context:** Phase 1 produced validated `Config` values; phase 2 has to make
them take effect without leaking config types across every crate boundary or
adding unnecessary dependencies.

**Decision:**
- `crates/au/src/cli.rs` hand-parses arguments (`--help`, `--version`,
  `--config`, `--shell`, `--working-dir`, `--log-level`, plus `--trace` and
  `--allow-osc52`), supports `--flag value` and `--flag=value`, and exits with
  code 2 and a usage hint on bad input. No `clap` dependency for nine flags.
- Config loading is non-fatal at startup: a read/parse/validation error is
  printed to stderr with its field path and file, then defaults are used.
  CLI overrides (shell, working directory, OSC 52 allow) are applied after
  loading and feed the same `Config` passed to `au-app::Options`.
- Logging keeps the existing tiny stderr subscriber (no
  `tracing-subscriber` dependency) extended with level filtering.
  `--log-level` selects the threshold (default `warn`); `--trace` implies
  `trace` when no explicit level is given and still controls per-frame timing
  lines.
- `au-app` constructs the shell command from config (`ShellCommand` with
  optional args and a `~`-expanded working directory), creates `Terminal`
  with `general.scrollback`, and honors `general.cursor_blink` and
  `general.wheel_scroll_lines`.
- Crate boundaries stay intact: `au-text` gained
  `FontSystem::with_family(size, Option<&str>)` / `set_family`; `au-render`
  owns a sRGB `Palette` + `RendererConfig { font_size, font_family, palette }`
  and `au-app` converts `au_config::Theme` into that palette. `au-render`
  does not depend on `au-config`. The renderer uses the configured cursor
  color for the cursor cell instead of only swapping cell colors.
- OSC 52 policy: `deny` ignores requests, `allow` applies them, and `ask`
  queues the bounded request batch and prompts non-blockingly via the window
  title (`y`/`Enter` allows, `n`/`Escape` denies, other keys are swallowed
  while the prompt is open). Requests arriving while a prompt is open are
  denied, so memory stays bounded. Window titles from OSC 0/2 are now synced
  to the window (previously only stored in the core) and restored after a
  prompt.

**Why:** Keeping renderer/app boundaries free of config-crate coupling keeps
each crate independently testable and matches the one-way dependency graph.
Hand-parsing avoids a large dependency for a small flag set, and falling back
to defaults on config errors matches the M5 exit criterion that config
mistakes stay friendly and non-fatal.

**Alternatives:** Adding `clap` (rejected for now: extra dependency and
compile time for nine flags); adding `tracing-subscriber` (rejected: the
custom subscriber needs only level filtering and already supports `--trace`
format; can revisit when file logging/rotation is needed); making config
errors abort startup (rejected: a typo in a config file should never brick
the terminal); blocking native dialogs for `ask` (rejected: violates the
never-block-the-UI-thread rule and adds a dependency).

**Consequences:** `ask` confirmation is keyboard-driven and only visible in
the window title until a richer in-window prompt exists; phase 3 may replace
it. Per-frame timing still uses `--trace`, not `--log-level`. Hot reload and
documentation updates remain phase 3.

---

## 0014: Configuration hot reload via `notify` and live renderer updates

**Date:** 2026-12-25 · **Milestone:** M5 (phase 3)

**Context:** M5 requires editing config/theme files without restarting the
terminal, while keeping the UI thread non-blocking, memory bounded, and
invalid saves non-fatal.

**Decision:**
- `au-config` exposes `watch(config_path, theme_path, on_change)` returning a
  `ConfigWatcher` that owns a `notify::RecommendedWatcher`. It watches the
  nearest existing ancestor directory of the config file (and of the resolved
  theme file), non-recursively. Access/Other events and events for unrelated
  files are ignored unless the direct parent is missing (we are waiting for
  the directory to appear).
- `Config` keeps `theme_path` (the resolved theme file, if `theme` was set) so
  the app knows both files to watch. Watchers are re-armed after every reload
  attempt, so a newly created config directory or a changed `theme` path is
  picked up.
- Watcher callbacks are debounced in `au-config` for a short quiet period
  (60 ms) before invoking the caller; editors often truncate a file and write
  its new contents in separate steps, and without the delay a live reload
  could read an empty or half-written save (an empty TOML file is valid and
  would transiently reset the running config to defaults).
- `au-app` receives debounced watcher callbacks through a capacity-1
  `crossbeam-channel` (`try_send`); only a successful send wakes the event
  loop with a new `UserEvent::ConfigChanged`. This coalesces event storms and
  keeps the queue bounded.
- On `ConfigChanged`, the UI thread reloads from the explicit `--config` path
  or the platform default, reapplies CLI `Overrides` (`--shell`,
  `--working-dir`, `--allow-osc52`), and swaps `Config`. On error it logs a
  warning and keeps the previous good configuration (startup still falls back
  to defaults, as ADR 0013).
- Live application: `au-render` gained `set_palette` and `set_font` (which
  invalidate all rows and glyph caches; `set_font` re-measures metrics and the
  app re-syncs grid/PTY size); `general.cursor_blink` and
  `general.wheel_scroll_lines` are read from `Config` on each use; a pending
  OSC 52 `ask` prompt is resolved if the policy changes away from `ask`.
  `general.shell`, `working_directory` and `scrollback` are only read when
  starting a shell/terminal, so they apply on next launch (documented).
- Dependency note: `notify` 9.0.1 is licensed **CC0-1.0**, a public-domain
  dedication compatible with the project's MIT OR Apache-2.0 licensing. It is
  an explicit exception to the allow-list in `agents.md` §8, justified because
  `plan.md` §4 selected `notify` for cross-platform hot reload; no GPL/AGPL
  code is introduced. notify 9 requires Rust 1.91 (workspace MSRV is 1.100).

**Why:** Directory watching plus filename filtering avoids missing atomic
saves (temp file + rename) common in editors; re-arming on reload handles
missing/created config directories and theme path changes without maintaining
complex watch-set diffs. A single-slot channel makes rapid editor writes
cheap and preserves the bounded-memory rule.

**Alternatives:** Polling `mtime` from a timer thread (rejected: chosen design
in `plan.md` uses notify, and polling adds latency or I/O on every interval);
watching files directly with notify (rejected: editors replace files, which
breaks file-level watches on some backends); falling back to defaults on a
reload error (rejected: half-written saves would blank a live terminal; keep
last good config); applying shell/cwd/scrollback live (rejected: shell and
working directory are spawn-time properties and changing the scrollback cap
would need history eviction semantics and selection/offset adjustment).

**Consequences:** Config/theme changes apply with small filesystem-event
latency. Invalid saves are safe but require fixing plus another save/event
(or touching the file). WSL2 paths under `/mnt/c` may not emit inotify events,
and editing targets of symlinks outside the watched directories may not
trigger; both are documented in `docs/PLATFORMS.md`. Tests cover config and
theme write events, rapid write settling, missing-directory creation,
unrelated-file filtering and override precedence. A live Windows pass on
2026-12-25 found the truncate-before-write race, which the debounce fixes.

---

## 0015: ConPTY edge cases — exit drain order, alt-screen resize, storms

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** Validating the three ConPTY edge cases in `plan.md` §7 (resize
during the alternate screen, exit codes, redraw storms) exposed one real bug:
on Windows the output pipe does not reach EOF when the child exits; the
console host keeps it open until `ClosePseudoConsole`. `au-app` dropped the
session and the output receiver together on exit, discarding output that the
console host still had queued (empirically, a trailing marker and the
`ESC[?25h` cursor restore). The bounded reader also had no wakeup on EOF, so
the event loop could not tell an empty queue from a closed pipe.

**Decision:**
- `spawn_reader_notifying` drops its channel sender before its final
  `notify()`, so a wakeup caused by EOF observes `TryRecvError::Disconnected`.
  Non-notifying `spawn_reader` keeps the same drain behaviour.
- `au-app` keeps the output receiver after signaling shell exit: `try_wait`
  drops the `Session` (closing the pseudoconsole, which flushes pending output
  and lets the console host exit), records the status in `pending_exit`, and
  `drain_output` keeps feeding the terminal until the receiver disconnects,
  then shows the exit title. `output` is declared before `session` in `App`
  so a window close drops the receiver first and unblocks a reader thread
  parked on a full bounded channel before closing the pseudoconsole.
- Exit titles are formatted as `au — shell exited (code N)` (or
  `(terminated)` when no code is reported) instead of `Debug` output; Win32
  exit codes keep their signed 32-bit bit pattern (`exit /b -1` → `-1`).
- Resize during the alternate screen needs no pty-side workaround: ConPTY
  accepts `ResizePseudoConsole` on the alt screen, the child observes the new
  dimensions, ConPTY emits `CSI 8 ; rows ; cols t` plus a line-cleared repaint,
  and `au-core` ignores `CSI t` (the app already resized the grid) and clamps
  or expands the alternate screen without reflow.
- Redraw storms and teardown rely on the existing bounded channel for
  backpressure; probes confirmed `ResizePseudoConsole` and `Session::drop`
  return promptly with a full output pipe and a reader thread parked on a
  full channel, so no extra threads or timeouts were added.

**Why:** Closing the pty is the only way ConPTY flushes its trailing output,
and the receiver must outlive the session for that drain to complete. Keeping
the ordering explicit in the app (instead of adding sleeps or a timeout) is
deterministic and preserves the bounded-memory design.

**Alternatives:** draining until EOF before dropping the session (rejected:
the output pipe never closes until `ClosePseudoConsole` is called); waiting a
fixed grace period after `try_wait` before dropping the session (rejected:
racy and adds latency to every shell exit); dropping `session` and `output`
together as before (rejected: loses final output).

**Consequences:** Shell exit updates the title only after the final output
has drained; if the reader thread exits early (read error) the app clears the
output receiver and shows the title once `try_wait` reports exit. Tests added
in `crates/au-pty/tests/shell_roundtrip.rs` (exit-code table, trailing output
after close, redraw-storm backpressure, prompt drop under storm, EOF
notification) and `crates/au-app/tests/conpty_edges.rs` (alternate-screen
resize end to end through `au-core`). The Windows manual visual pass in
`docs/DAILY-DRIVER.md` remains for real full-screen apps.

---

## 0016: IME preedit as a renderer overlay and Option-as-Meta via winit

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** The M6 input item covers IME composition for CJK input methods,
dead keys (notably macOS dead keys, which winit only delivers when IME is
enabled), and an Option-as-Meta mode for macOS. A terminal must show the
composition string at the cursor without modifying the grid or sending
uncommitted text to the PTY, and Option handling on macOS must not break
normal compose/dead-key input by default.

**Decision:**
- The window enables IME (`set_ime_allowed(true)`, purpose `Terminal`) and
  keeps the candidate window anchored at the terminal cursor cell with
  `set_ime_cursor_area`. The app caches the last notified rectangle so output
  storms do not spam redundant platform updates.
- `au-render` owns a presentation-only `Preedit { text, cursor }` overlay.
  `Renderer::draw` lays it out over the view starting at the live cursor cell
  using grapheme clusters (`unicode-segmentation`/`unicode-width`, already
  workspace dependencies used by `au-core`): wide clusters occupy two cells
  with a wide-tail cell, text wraps at the right edge and clips at the bottom,
  cells carry a single underline, and the IME cursor byte range is reversed.
  Rows covered by the old or new overlay are rebuilt even without terminal
  damage; clearing the overlay rebuilds them from the viewport, restoring the
  cells beneath. `au-app` hides the normal block cursor while composing.
- `Ime::Commit` clears the overlay and writes the UTF-8 string through the
  normal input path (snap to bottom, restart blink, no bracketed-paste
  markers). Clearing events, focus loss, and entering the OSC 52 `ask` prompt
  drop the overlay; the prompt suppresses composition and commit.
- Dead keys use the platform paths: winit's translated key text on Windows
  and X11, and IME preedit/commit on macOS (enabled by the IME switch above).
- macOS Option-as-Meta is `general.option_as_meta = "none" | "left" |
  "right" | "both"` in `au-config` (default `"none"`, preserving Option's
  compose/dead-key behavior). `au-app` maps it to winit's macOS
  `OptionAsAlt` setting on window creation and on config reload; winit then
  rewrites affected key events to the unmodified layout character with Alt
  set, so the existing `au-input` encoding produces the `ESC` prefix without
  app-side special cases. Other platforms accept and ignore the setting.

**Why:** Keeping composition out of `au-core` preserves the pure terminal
state and ensures uncommitted text never reaches the PTY; rebuilding only the
overlay rows fits the existing damage/row-buffer renderer. Using winit's
`OptionAsAlt` avoids reimplementing macOS keyboard layout and dead-key
translation in `au-app`.

**Alternatives:** inserting preedit text into the terminal grid (rejected:
would corrupt application output and require synthetic erase on cancel);
showing preedit in the window title (rejected: poor UX, cannot show cursor
range or wrapping); handling Option-as-Meta by inspecting
`KeyEvent::key_without_modifiers` (rejected: shifts/control/layout edge cases
are handled more correctly by winit's event rewriting).

**Consequences:** The renderer now depends on the workspace
`unicode-segmentation` and `unicode-width` crates (both already used by
`au-core`; MIT/Apache-compatible). Composition state is cleared on focus loss
and before OS clipboard prompts. Unit tests cover `option_as_meta` parsing and
validation in `au-config` and grapheme/wide/wrapping/cursor/clipping layout in
`au-render`. Real CJK IME and macOS Option/dead-key checks remain manual items
in `docs/DAILY-DRIVER.md`.

---

## 0017: Focus reporting — synthetic mouse releases before focus-out

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** DECSET 1004 was parsed and `au-input::encode_focus` emitted
`ESC[I`/`ESC[O`, but focus changes only wrote those bytes. Losing focus while a
mouse button was held (for example mid-drag) left the application believing the
button was still down: pointer-up may never arrive, and button-up events can be
lost when winit stops delivering mouse events while unfocused.

**Decision:**
- `au-app` centralizes the encoding in `focus_report_bytes`: on focus gain it
  only appends `ESC[I`. On focus loss, it maps the last pointer position to a
  live screen cell with `live_screen_cell` (subtracts scrollback offset and
  rejects rows or columns outside the live screen), then encodes a `Release`
  for each held left/middle/right button through `au-input::encode_mouse` using
  the current modifiers, active mouse mode and legacy/SGR encoding, followed
  by `ESC[O`. Mouse releases are omitted naturally when mouse reporting is off.
- The focus-out bytes are written with `write_raw_input` (so scrollback view is
  not snapped). Focus loss also clears held-button state, selection/drag and
  multi-click tracking, and drops any inline IME preedit via `apply_preedit`.
- Tests: `au-core` covers 1004 toggling, alt-screen carry and RIS reset;
  `au-app` covers release-before-focus-out, disabled modes, legacy and SGR
  encodings, and rejection of scrollback-only rows. The Windows live check verified 1004 focus
  in/out and release-before-focus-out with a held button; Linux/macOS manual
  passes remain in `docs/DAILY-DRIVER.md` alongside the other manual mouse
  checks.

---

## 0018: Multi-window and per-tab sessions with a rendered tab bar

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** The application had one `App` holding one window, renderer,
terminal and pty session. Tabs and multiple windows require more than one live
terminal while keeping the UI thread non-blocking, bounded pty channels,
independent scrollback and prompts, and a clear owner for winit window events.

**Decision:**
- **Ownership split.** `App` keeps app-wide state (config, config watcher,
  clipboard, overrides, trace counters and event-loop proxy) plus a
  `HashMap<WindowId, WindowState>`. A `WindowState` owns its winit window,
  `Renderer`, active tab index, cursor-blink phase, pointer/modifier/IME/
  selection state and a non-empty `Vec<Tab>`. A `Tab` owns its
  `au-core::Terminal`, shell `Session`, bounded output receiver, pending exit
  status/title and OSC 52 prompt. Dropping a tab drops its receiver before its
  session so a reader parked on a full bounded channel unblocks before the
  pseudoconsole closes.
- **Event routing and background tabs.** Every spawned session gets a
  monotonically increasing `SessionId`; reader-thread callbacks send
  `UserEvent::PtyOutput(id)`. Output events locate the owning window/tab and
  drain only that tab into its terminal, so hidden tabs keep consuming output
  and updating their titles. `about_to_wait` polls child exit for every tab;
  each exit uses the existing close-session-then-drain-to-EOF ordering.
- **Window/tab lifecycle.** Initial `resumed` creates one window only when none
  exist. Shortcuts: `Ctrl+Shift+T`/`Cmd+T` new tab, `Ctrl+Shift+W`/`Cmd+W`
  close active tab, `Ctrl+Shift+N`/`Cmd+N` new window, `Ctrl+Tab`/
  `Ctrl+Shift+Tab` (also `Ctrl+PageDown`/`PageUp` and `Cmd+Shift+]`/`[`) cycle
  tabs. Closing the last tab closes the window; closing the last window exits
  the event loop. Resize, font and scale changes update every tab's terminal
  and pty, not only the active one. Config hot reload applies appearance,
  blink, Option-as-Meta and pending clipboard-prompt policy resolution to all
  windows.
- **Renderer tab bar.** `au-render` reserves the top cell row (`top_offset`)
  for the tab bar, reducing the terminal grid by that row. `Renderer::set_tabs`
  supplies titles and the active index; equal-width `tab_span` segments show
  `index: title` with clipped grapheme-cluster titles, a selection-highlight
  background and bold text for the active tab, on a faint inactive strip. The
  tab bar has its own row instance buffer but shares the glyph atlases and
  overflow-eviction/rebuild loop with terminal rows. `Renderer::tab_at` maps
  pointer pixels over the bar to a tab index; `invalidate` forces a full
  rebuild when the active tab changes. Pointer-to-cell conversions, IME
  cursor rectangles and mouse reporting subtract the tab-bar height so chrome
  is never treated as terminal content.
- **Per-tab interaction state.** Selection and scrollback live in each
  `Terminal`; switching tabs invalidates render caches and resets pointer/
  drag/mouse state. IME preedit is window-level for the active tab and cleared
  on switch/focus loss/prompt; IME candidate positioning includes the tab-bar
  offset. OSC 52 `ask` prompts are stored on the originating tab and only
  capture keys when that tab is active; the window title shows the prompt
  while active and the tab label shows `clipboard?`. Background tabs retain
  their exit title until selected.
- **Tests and verification.** Renderer tests cover `tab_span`/`hit_tab`
  partitioning and layout invalidation after reserving the tab row;
  `au-app` tests cover shortcut recognition, tab-title precedence, tab cycle/
  close index math and per-tab output drain/EOF. A live Windows pass verified
  the rendered tab bar, new tab, previous-tab switching, independent command
  output preserved across switch and close, new window, closing the last tab/
  window and process exit. Tab-bar mouse clicks, background-output drain and
  Linux/macOS passes remain in `docs/DAILY-DRIVER.md`.

**Alternatives:** creating one event loop/App per window (rejected: winit's
event loop must stay on the main thread and this would complicate shared
config/clipboard/proxy ownership); a native/OS tab strip (rejected: not
portable and would not participate in the glyph atlas); showing the tab bar
only when more than one tab exists (rejected: adding a tab would change the
grid size and resize every pty); storing tab labels in terminal cells
(rejected: would leak UI state into `au-core`).

**Consequences:** Every window now always loses one terminal row to the tab
bar; tab widths are equal and titles clip rather than scrolling. Tab-bar
left clicks switch tabs and other clicks/wheel over chrome are ignored. Focus
reporting remains active-tab-only on window focus changes, and tab switching
does not synthesize focus events. The UI thread still never waits on a pty:
each tab drains only bounded queues via `try_recv`, and closing drops
receivers before sessions. Multiple windows multiply per-tab scrollback and
sessions by user action (not untrusted output), each individually bounded.

---

## 0019: X11 primary selection and OSC 52 target routing

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** arboard's Linux backend supports X11 selections, but au's
clipboard adapter only used the default clipboard. Selecting text therefore
did not populate `PRIMARY`, middle-click paste was unavailable, and OSC 52
`p`/`s` silently targeted the clipboard. `au-core` stays pure and already
parses those targets into `ClipboardTarget`.

**Decision:**
- `au-app::clipboard` exposes `ClipboardSelection::{Clipboard, Primary}`. On
  Linux it uses arboard's `GetExtLinux`/`SetExtLinux` builders with
  `LinuxClipboardKind::{Clipboard, Primary}`; other hosts keep their single
  system clipboard and map `Primary`/`Select` to it. `PRIMARY_SELECTION` is a
  build-time Linux capability flag; arboard remains built without
  `wayland-data-control`, so native Wayland relies on XWayland/X11 and fails
  safely when no X11 display is available.
- OSC 52 set and query route `c` to `CLIPBOARD`; `p` and `s` map to X11
  `PRIMARY` (au has no xterm `selectToClipboard` mode, so the configurable `s`
  target defaults to primary). Secondary `q` remains unsupported. Policy
  checks and `ask` prompts are unchanged and cover all targets.
- On Linux, a left-button release that leaves a non-empty terminal selection
  mirrors it to `PRIMARY`. A middle-button press pastes `PRIMARY` through the
  normal bracketed-paste path only when mouse reporting is off, no drag is in
  progress and the pointer is not over chrome; with reporting on it remains an
  application mouse event. Explicit copy/paste shortcuts still use
  `CLIPBOARD`.
- Primary operations reuse the lazy `arboard::Clipboard` handle in `App`, so
  selection ownership stays alive while the app runs; errors warn and behave
  as empty/failed like clipboard operations.

**Why:** Keeps X11 selection ownership at the app edge and reuses existing
selection, paste and OSC 52 policy behavior without adding platform types to
`au-core`.

**Alternatives:** linking X11 selection APIs directly (rejected: duplicates
arboard and adds platform dependencies); adding a config option for
select-to-clipboard semantics (rejected: X11 conventions are predictable here
and no config was requested); mapping `s` to `Secondary` (rejected: xterm's
`q` is secondary while `s` is the configurable select target, defaulting to
primary). Native Wayland data-control is deferred.

**Tests and consequences:** Unit tests cover OSC 52 target routing for hosts
with and without primary selection and the middle-click/selection-release
gesture predicates; `cargo check --target x86_64-unknown-linux-gnu` verifies
the arboard Linux APIs compile. Live X11/XWayland verification remains in
`docs/DAILY-DRIVER.md`.

---

## 0020: Fractional scale synchronization for Wayland

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** Winit's Wayland backend negotiates `wp_fractional_scale_v1` and
`wp_viewport` and reports fractional scale factors plus physical
`inner_size()`. Fractional scales (125%, 150%, 175%) are common on Wayland
laptops, and scale/resize events can arrive separately. The renderer already
multiplied the base font size by an `f64` scale factor, but `au-app` only
re-measured the font on `ScaleFactorChanged`, relied on a later `Resized` for
the surface, could reflow PTYs with a stale intermediate grid, and kept a
cached physical IME cursor rectangle across scale changes.

**Decision:**
- Keep text rendered at physical resolution: font size is
  `base_font_size * scale_factor` (clamped to `0.25..=8.0`), with fractional
  factors such as 1.25/1.5/1.75 producing 20/24/28 px from the 16 px default.
  Winit owns the Wayland viewport destination; the wgpu surface is configured
  from the physical window size.
- `WindowState` reconciles scale and surface size from both events:
  `handle_resize` reads the window's current scale factor, and
  `handle_scale_factor` reads the window's current physical `inner_size()`.
  Both apply the scale, resize the surface, sync all tabs/PTYs once, and
  request a redraw. Identical repeat events are cheap no-ops in
  `Renderer::resize`/`set_scale_factor`/`sync_grid_size`.
- When the effective scale changes, `Renderer::set_scale_factor` re-measures
  the font, evicts glyph atlases/caches and invalidates row layouts; `au-app`
  additionally clears its cached IME cursor rectangle so winit recomputes the
  logical cursor area with the new scale. Pointer hit testing, tab geometry
  and cell sizing continue to use physical pixels.

**Why:** Winit already handles the Wayland protocol objects, so the app only
needs to treat fractional scale factors as first-class physical-pixel scales
and reconcile both event paths before reflowing. This keeps text sharp and
prevents stale intermediate grids or IME positions during scale changes.

**Alternatives:** rendering at an integer scale and letting the compositor
upscale (rejected: blurry text); overriding winit's suggested physical size
through `InnerSizeWriter` (rejected: winit's rounded logical size matches the
viewport destination); adding a direct `wp_viewporter` implementation
(rejected: duplicates winit's Wayland integration).

**Tests and consequences:** Renderer unit tests check exact fractional font
sizes at 1.25/1.5/1.75 and clamp/fraction preservation; layout tests cover
scaled metrics and invalidation. Live Wayland/Wayland-XWayland visual checks
(125/150/175%, pointer/IME alignment, output changes) remain in
`docs/DAILY-DRIVER.md`.

---

## 0021: Embed the app icon and attach it to windows

**Date:** 2026-12-25 · **Milestone:** M6

**Context:** `assets/` holds the logo source (`icon.svg`) and a 256×256 PNG
export (`icon-256.png`), but windows were created without an icon, so titlebars
and taskbars used the platform default. Winit accepts raw RGBA through
`window::Icon`; it has no SVG or PNG loader of its own.

**Decision:**
- Add the pure-Rust `png` crate (MIT OR Apache-2.0, already in the image-rs
  ecosystem) to `au-app` and embed `assets/icon-256.png` with
  `include_bytes!`, keeping the asset as the single source of truth and
  avoiding runtime file lookups or install-path assumptions.
- Decode the PNG once per `App` into 8-bit RGBA (`ALPHA | STRIP_16`
  transformations, validating color type/depth and byte count). Failures log
  a `tracing::warn!` and leave `icon` as `None` so startup never fails because
  of an icon.
- Apply `with_window_icon` to every window created by `create_window`; on
  Windows also apply `WindowAttributesExtWindows::with_taskbar_icon` with the
  same icon so the large taskbar icon matches the small titlebar icon. X11
  uses the window icon; Wayland ignores client window icons and macOS derives
  the Dock icon from the bundle.

**Why:** Runtime window icons are a winit-level feature and need no
platform-specific code beyond the existing `#[cfg(target_os = "windows")]`
adapter in `au-app`. `icon-256.png` already exists and fits the existing
dependencies/license policy.

**Alternatives:** adding the heavier `image` crate (rejected: only PNG
decoding is needed); pre-decoding to a raw RGBA source file (rejected:
duplicates the asset and breaks when the icon is updated); loading from disk
at runtime (rejected: fragile when installed/relocated); handling SVG at
runtime (rejected: winit needs RGBA and a full SVG renderer is unjustified).

**Tests and consequences:** Unit tests decode the embedded PNG and verify
256×256 RGBA output, transparent corners, opaque center and rejection of
invalid bytes. Executable `.ico`, `.icns` and `.desktop` icon installation
remain M7 packaging work; live icon checks are in `docs/DAILY-DRIVER.md`.

---

## 0022: Conformance baseline, parser fuzz target and M7 fixes

**Date:** 2026-12-25 · **Milestone:** M7

**Context:** M7 starts with conformance and fuzzing. The terminal had no
repeatable conformance run, and the only parser robustness check was the
proptest invariant test. Running esctest2 and vttest exposed both basic
compatibility gaps and a long list of xterm/VT420+ features outside the
current VT102 core.

**Decision:**
- Add a standalone cargo-fuzz crate in `fuzz/` depending on `au-core`.
  `parser` drives arbitrary bytes through random grid sizes (1x1 to 120x40),
  scrollback caps, chunking and a mid-run resize, asserts bounded scrollback
  and in-range cursor state, and touches responses, title/cwd, viewport,
  dump and selection snapshots. A nightly GitHub Actions workflow runs it
  with a 300 s budget; local validation ran 25 s clean.
- Fix basic conformance gaps without expanding into full VT420/xterm
  emulation: ED 3 clears scrollback only, DECSTR soft reset, DECRQCRA
  replies (with esctest's modern xterm checksum convention), REP, ANSI
  IRM/LNM, xterm 1048 save/restore, DECID, alternate-screen 47/1047/1049
  cursor/clear semantics, origin-mode cursor position reports, HPR, DECALN
  margin reset, OSC 0/1/2 window and icon titles, and xterm window-op
  size/title reports plus push/pop title pairs.
- Record the local baseline in `docs/VT-SUPPORT.md`: esctest2 invoked with
  `--expected-terminal=xterm --xterm-checksum=334` gave 294 passed, 40 known
  bugs and 306 failed assertions grouped into documented unsupported feature
  families; vttest 2.7 menus 1-4, 6, 8-10 were exercised with DA2 and
  DECREQTPARM report exceptions and menus 5/7/11/12 excluded. Keep the
  baseline as a living section and list the remaining gaps explicitly.

**Why:** A documented baseline catches regressions now and makes the
remaining compatibility work visible without pretending the terminal is
already a full xterm/VT420 implementation. The fuzz target adds the
state-machine coverage proptests cannot provide.

**Alternatives:** gating M7 on full xterm/VT420 emulation (rejected: those
features are outside v0.1); committing a WSL/Python PTY harness (rejected:
environment-specific; the commands and results are documented instead);
only documenting failures without fixing basics (rejected: DECSTR, REP,
IRM, DECRQCRA and alternate-screen behavior were low-risk and broadly
compatible).

**Tests and consequences:** Unit tests, a new `conformance-editing.vtt`
fixture and existing fixtures/proptests cover the new behaviors. The 306
esctest assertion failures remain documented exceptions; visual review of
vttest screen dumps remains a manual release check.

---

## 0023: PTY input writes run on a per-tab writer thread

**Date:** 2026-12-26 · **Milestone:** M7

**Context:** The UI event loop called blocking `write_all` on the pty master.
A child that stopped reading stdin could fill the pipe buffer and freeze the
UI on input, paste or query replies.

**Decision:** Each tab clones the pty input pipe and hands it to a background
writer thread fed by a bounded queue. UI writes and terminal responses only
enqueue bytes; excess input is dropped with a debug log instead of blocking.
The original session keeps its writer for resize and child polling, and the
queue is dropped before the session when a tab closes.

**Alternatives:** Non-blocking pty handles with writable-event handling
(rejected: more platform-specific state in the event loop); unbounded writer
queues (rejected: memory growth when the child stops reading); queueing
resize behind input writes (rejected: resize would wait on a blocked input
write).

**Tests and consequences:** `shell_roundtrip` writes through a cloned input
handle; `au-app` tests cover bounded drain and input-queue overflow. Live
OS stress testing of a non-reading child remains a manual check.

---

## 0024: Alternate-screen wheel scrolls with cursor keys

**Date:** 2026-12-26 · **Milestone:** M7

**Context:** On the primary screen, wheel input with mouse reporting off
scrolls scrollback. On the alternate screen there is no scrollback, so wheel
events were dropped whenever an app such as `less` or `vim` had not enabled
mouse reporting. Users expect the wheel to scroll alternate-screen apps.

**Decision:** With mouse reporting off on the alternate screen, translate
wheel input into `Up`/`Down` cursor keys, repeating for the configured wheel
line count and respecting application cursor mode (`DECCKM`). Mouse-reporting
apps keep receiving wheel mouse events; the primary screen keeps scrolling
scrollback.

**Alternatives:** xterm mode 1007 gating (rejected: no current consumer and
xterm's alternate scroll is on by default); sending keys even when mouse
reporting is enabled (rejected: apps asked for wheel mouse events); one
key per wheel event regardless of `wheel_scroll_lines` (rejected: ignores the
configured scroll amount).

**Tests and consequences:** Unit tests cover wheel-step conversion and cursor
key encoding; a live Windows alternate-screen key probe logged the expected
cursor keys. Alternate-screen apps that do not respond to cursor keys remain
unaffected by design.
