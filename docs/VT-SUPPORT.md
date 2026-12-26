# VT support matrix

What `au-core` understands today. Status values: **supported**, **partial**,
**unsupported** (silently consumed or ignored), **planned**.

The fixture suite in `crates/au-core/tests/fixtures/` is the ground truth for
behavior; this table is the human-readable index.

## Controls (C0)

| Sequence | Name | Status |
|---|---|---|
| `BEL` (0x07) | Bell | partial (ignored, no audio/visual bell yet) |
| `BS` (0x08) | Backspace | supported |
| `HT` (0x09) | Tab | supported (stops every 8, settable via `HTS`/`TBC`, preserved across resize/reflow) |
| `LF`/`VT`/`FF` (0x0A-0x0C) | Line feed | supported |
| `CR` (0x0D) | Carriage return | supported |
| `SO`/`SI` | Charset shift (G1/G0) | supported (ASCII and DEC graphics) |
| `ESC` (0x1B) | Escape | supported (parser) |

## Escape sequences (ESC)

| Sequence | Meaning | Status |
|---|---|---|
| `ESC 7` / `ESC 8` | Save/restore cursor (DECSC/DECRC) | supported (saves/restores pen, cursor, pending wrap and origin mode) |
| `ESC D` | Index | supported |
| `ESC E` | Next line | supported |
| `ESC M` | Reverse index | supported |
| `ESC H` | Set tab stop (HTS) | supported |
| `ESC ( x` / `ESC ) x` | Designate G0/G1 charset | supported (`0` DEC graphics, `B` ASCII) |
| `ESC Z` | DECID | supported (replies with the VT102 primary DA `ESC[?6c`) |
| `ESC c` | Full reset (RIS) | supported |
| `ESC # 8` | Screen alignment test (DECALN) | supported (fills with `E`, homes cursor, clears top/bottom margins) |

## CSI sequences

| Final | Meaning | Status |
|---|---|---|
| `A` `B` `C` `D` | Cursor up/down/right/left | supported |
| `E` `F` | Next/previous line | supported |
| `a` | Horizontal position relative (HPR) | supported |
| `G` | Cursor horizontal absolute | supported |
| `H` `f` | Cursor position | supported (origin mode aware) |
| `d` | Line position absolute | supported |
| `` ` `` | Horizontal position absolute | supported |
| `I` `Z` | Forward/backward tab | supported |
| `g` | Tab clear (TBC 0/3) | supported |
| `J` | Erase in display (0/1/2/3) | supported (`3` clears scrollback and leaves the screen untouched) |
| `K` | Erase in line (0/1/2) | supported |
| `X` | Erase characters | supported |
| `@`, `P` | Insert/delete characters | supported |
| `b` | Repeat preceding graphic character (REP) | supported (grapheme-aware; left/right margins not implemented) |
| `L`, `M` | Insert/delete lines | supported (inside scroll region) |
| `S`, `T` | Scroll up/down | supported |
| `r` | Set scroll region (DECSTBM) | supported |
| `m` | SGR | supported (see below) |
| `h` / `l` | Set/reset modes | supported for the modes below and ANSI modes 4/20 |
| `s` / `u` | Save/restore cursor (ANSI) | supported (restores origin mode with the cursor) |
| `! p` | Soft terminal reset (DECSTR) | supported (resets modes, pen, margins and saved cursor; leaves screen/cursor contents) |
| `n` | Device status report | supported (`5`, `6`; cursor position is relative in origin mode; xterm DSR extensions unsupported) |
| `* y` | DECRQCRA rectangle checksum | partial (16-bit character sum, blank cells as spaces; absolute screen coordinates only) |
| `c` | Device attributes | partial (primary DA replies as VT102 `ESC[?6c`; `CSI ? c`/`ESC Z` DECID replies likewise; DA2/DA3 not answered) |
| `t` | xterm window operations | partial (18/19 size reports, 20/21 title reports, 22/23 push/pop title; geometry, iconify, fullscreen and resize ops ignored) |
| `x` | Request terminal parameters (DECREQTPARM) | unsupported |

### Modes (`DECSET`/`DECRST`, private `?`)

| Mode | Meaning | Status |
|---|---|---|
| 1 | Application cursor keys | supported (`au-input` key encoding) |
| 6 | Origin mode | supported |
| 7 | Autowrap (DECAWM) | supported |
| 12 | Cursor blink | supported (530 ms phase, reset on input/output; `general.cursor_blink = false` disables blinking) |
| 25 | Cursor visible | supported |
| 47, 1047 | Alternate screen | supported (47/1047 preserve buffer contents; 1047 clears the alternate buffer on exit) |
| 1048 | Save/restore cursor | supported (xterm alias for DECSC/DECRC) |
| 1049 | Alternate screen + cursor save | supported |
| 1000, 1002, 1003 | Mouse reporting (press, drag, motion) | supported (`au-input` + `au-app` pointer mapping; legacy X10 bytes or SGR) |
| 1004 | Focus events | supported (`ESC[I` / `ESC[O`; loss also releases held mouse buttons first) |
| 1006 | SGR mouse encoding | supported |
| 2004 | Bracketed paste | supported (`au-input` paste encoding + Ctrl+Shift+V / Cmd+V / Shift+Insert) |

ANSI modes: `4` (IRM insert mode) and `20` (LNM linefeed mode) are supported.

### SGR

Supported: reset (`0`), bold (`1`), dim (`2`), italic (`3`), underline with
styles (`4`, `4:1` single, `4:2` double, `4:3` curly, `4:4` dotted, `4:5`
dashed, `4:0` off), reverse (`7`), strikethrough (`9`), resets
(`21`/`22`/`23`/`24`/`27`/`29`), 16 colors (`30-37`, `40-47`, `90-97`,
`100-107`), defaults (`39`, `49`), 256-color and truecolor (`38;5;n`,
`38;2;r;g;b`, `48;…`, including the colon forms).

Not yet: blink (`5`), hidden (`8`), overline (`53`), underline color (`58`).
`21` is treated as bold-off like xterm rather than double underline; use the
colon form `4:2` for double underline.

## OSC

| Code | Meaning | Status |
|---|---|---|
| 0, 1, 2 | Window/icon title | supported (stored per terminal; OSC 0 sets both, OSC 1 the icon label, OSC 2 the window title; the window title is temporarily replaced by the OSC 52 `ask` prompt) |
| 7 | Working directory | supported (stored raw as `file://…`) |
| 8 | Hyperlinks | supported (per-cell link with URI and optional `id`; hover shows pointer, Ctrl/Cmd+click opens only `http`/`https`/`mailto`) |
| 52 | Clipboard | supported with policy (`clipboard.osc52 = deny|allow|ask`, default deny; `--allow-osc52` forces allow); `ask` prompts via the window title (`y`/`Enter` allow, `n`/`Escape` deny); `c` maps to `CLIPBOARD`, `p`/`s` map to X11 `PRIMARY` (system clipboard fallback on other hosts), `q` unsupported; `?` queries answered, empty data clears; payload bounded (256 KiB decoded, 64 pending requests) |
| 4, 5, 10, 11, 12 | Color set/query | unsupported |

OSC input is buffered up to the largest accepted OSC 52 payload plus framing
(349,544 bytes); bytes beyond that are discarded until the terminator.

## Printing

| Feature | Status |
|---|---|
| ASCII | supported |
| Wide characters (CJK) | supported (wide cells are kept as intact pairs) |
| Combining marks | supported (attached to the preceding cell; extra cluster data capped at 64 bytes, excess marks dropped) |
| Grapheme clusters (emoji ZWJ sequences, flags, skin tones, variation selectors, combining marks) | supported (segmented with `unicode-segmentation`; one cell per cluster; color emoji render via an RGBA atlas; clusters split across reads are rejoined) |
| Grapheme cluster rendering | partial (each cluster is shaped as one run; complex multi-glyph clusters render their primary glyph) |
| DEC Special Graphics (line drawing) | supported |
| Background color erase (BCE) | supported for erase/insert/scroll |

## Resize

| Feature | Status |
|---|---|
| Primary screen reflow (soft-wrapped lines) | supported |
| Pending wrap at the right margin | supported (preserved across reflow) |
| Scrollback reflow | supported (rows move between screen and history) |
| Cursor anchoring when shrinking | supported for content above the cursor |
| Alternate screen | partial (clamped/expanded; apps redraw after the resize) |
| Wide characters across a rewrap boundary | supported (pairs never split) |

## Interaction (`au-app`)

| Feature | Status |
|---|---|
| Scrollback view | supported (wheel when mouse reporting is off; `PageUp`/`PageDown` page, `Shift`+arrows line, `Shift+Home`/`Shift+End` top/bottom; live cursor hidden while scrolled; input or new output snaps to the live bottom; alternate screen has no scrollback and wheel sends Up/Down cursor keys to the app when mouse reporting is off) |
| Selection | supported (drag linear; double-click whitespace-delimited word/URL; triple-click line; `Shift`+click extends; wide glyphs widen to include both halves; selected text trims trailing spaces and joins soft-wrapped rows) |
| Copy | supported (`Ctrl+Shift+C`, `Ctrl+Insert`, `Cmd+C` on macOS; system clipboard via `arboard`) |
| Paste | supported (`Ctrl+Shift+V`, `Shift+Insert`, `Cmd+V`; wrapped in bracketed paste markers when mode 2004 is set) |
| Primary selection | supported on Linux/X11 (`PRIMARY` updated on selection release; middle-click pastes when mouse reporting is off; available via XWayland under Wayland) |
| Hyperlinks (OSC 8) | hover shows the pointer cursor; `Ctrl`/`Cmd`+click opens allowed URIs in the OS handler (no confirmation prompt yet) |
| Resize/alt-screen | clears the active selection; scrollback offset is clamped/cleared |

Not yet: native Wayland primary selection without XWayland, mouse-reporting
override modifier for local selection while an app has mouse mode enabled,
kitty keyboard protocol.

## Known gaps

- `DECRQSS`, `DECRQM`, `DECREQTPARM` and other DCS payloads are consumed and ignored.
- `DA2`/`DA3`, xterm DSR extensions, `XTREPORTSGR`, XTSAVE/XTRESTORE and
  `DECSCL` conformance levels are not implemented.
- Left/right margins (`DECLRMM`/`DECSLRM`) and margin-aware movement, editing
  and scrolling; reverse wraparound (mode 45); column insert/delete
  (`DECIC`/`DECDC`) and back/forward index (`DECBI`/`DECFI`).
- Selective erase/protection (`DECSCA`, `DECSED`, `DECSEL`) and rectangular
  operations (`DECCARA`, `DECRARA`, `DECERA`, `DECSERA`, `DECFRA`, `DECCRA`).
- OSC 4/5/10/11/12 color changes/queries (palette configuration belongs to
  `au-config`/`au-render`), SGR video-attribute reporting, window geometry
  operations and push/pop of window-manager state.
- Mouse-reporting override modifier for local selection, native Wayland
  primary selection without XWayland, kitty keyboard protocol (see
  Interaction).

## Conformance runs

Local baseline run on 2026-12-25 against `au-core` in an 80x24 PTY harness
(`au-harness`, wiring `Terminal::advance` and terminal responses through a
real PTY). These are pre-release baselines, not a substitute for the live
desktop checklist in [DAILY-DRIVER.md](DAILY-DRIVER.md).

### esctest2

Invoked as `esctest.py --expected-terminal=xterm --xterm-checksum=334`.
Result: **294 passed, 40 known bugs, 306 failed** (640 tests). There were no
crashes or hangs; every failure is an assertion/timeout for a feature in the
families below. (Known bugs are esctest's own xterm deviation records, not
failures of au.)

| Unsupported feature family | Failed assertions | Representative classes/tests |
|---|---:|---|
| Left/right margins (`DECLRMM`/`DECSLRM`) and margin-aware movement/edit/scroll | 56 | `CUPTests`, `BSTests`, `CUBTests`, `DECSET_DECAWM_Tests`, `REPTests`, `SMTests` |
| Protection and rectangular operations | 89 | `DECCARA_*`, `DECRARA_*`, `DECSEDTests`, `DECSELTests`, `DECERATests`, `DECFRATests`, `DECCRATests` |
| Color changes/queries and SGR reporting (`OSC 4/5/10/11/12`, `XTREPORTSGR`) | 62 | `Change*ColorTests`, `Reset*ColorTests`, `NonColorSGRTests`, `IndexedColorSGRTests`, `DirectColorSGRTests` |
| Mode/setting/status/window queries and DA/XTSAVE | 73 | `DECRQMTests`, `DECRQSSTests`, `DECDSRTests`, `XtermWinopsTests`, `DATests`, `DA2Tests`, `DECSCLTests`, `XtermSaveTests` |
| Other editing/extension modes | 26 | `DECBITests`, `DECFITests`, `DECICTests`, `DECDCTests`, `DECSETTests`, `DECSET_RevWrap_Tests` |

### vttest

`vttest 2.7 (20241208)`, invoked as `vttest -u 24x80.80` through the same
80x24 PTY harness with automated menu navigation (each menu runs all
subchoices; `Push <RETURN>` prompts are answered automatically).

- Menus 1 (cursor movements), 2 (screen features), 3 (character sets),
  4 (double-sized characters), 8 (VT102 insert/delete), 9 (known bugs) and
  10 (reset/self-test) completed and returned to the main menu without a
  crash or stall.
- Menu 6 (terminal reports): DSR 5/6 and primary DA (`ESC[?6c`, VT102)
  report correctly; `DA2` (secondary DA) reports `failed` and
  `DECREQTPARM` reports `Bad format` because those responses are not
  implemented (see Known gaps). `DA3` correctly reports not supported at the
  VT102 level.
- Menus 5 (keyboard), 7 (VT52), 11 (non-VT100/VT220+) and 12 (test
  parameters) are not part of this baseline; VT52 mode is intentionally
  unsupported. Visual review of the generated screen dumps remains in the
  manual release pass.

### Fuzzing

`fuzz/fuzz_targets/parser.rs` is a cargo-fuzz `libFuzzer` target for
`au-core`: arbitrary bytes drive random grid sizes (1x1..120x40), scrollback
caps, input chunking and a mid-run resize, then assert bounded scrollback and
in-range cursor state before exercising read-only snapshots. A local
`cargo +nightly fuzz run parser -- -max_total_time=25` run completed 28,236
executions (~1,045 exec/s, peak RSS ~444 MB) with no crashes or saved
artifacts. The nightly CI workflow runs the same target with a time budget.
