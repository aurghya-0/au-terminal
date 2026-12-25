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
| `HT` (0x09) | Tab | supported (stops every 8, settable via `HTS`/`TBC`) |
| `LF`/`VT`/`FF` (0x0A-0x0C) | Line feed | supported |
| `CR` (0x0D) | Carriage return | supported |
| `SO`/`SI` | Charset shift (G1/G0) | supported (ASCII and DEC graphics) |
| `ESC` (0x1B) | Escape | supported (parser) |

## Escape sequences (ESC)

| Sequence | Meaning | Status |
|---|---|---|
| `ESC 7` / `ESC 8` | Save/restore cursor (DECSC/DECRC) | supported |
| `ESC D` | Index | supported |
| `ESC E` | Next line | supported |
| `ESC M` | Reverse index | supported |
| `ESC H` | Set tab stop (HTS) | supported |
| `ESC ( x` / `ESC ) x` | Designate G0/G1 charset | supported (`0` DEC graphics, `B` ASCII) |
| `ESC c` | Full reset (RIS) | supported |
| `ESC # 8` | Screen alignment test (DECALN) | supported |

## CSI sequences

| Final | Meaning | Status |
|---|---|---|
| `A` `B` `C` `D` | Cursor up/down/right/left | supported |
| `E` `F` | Next/previous line | supported |
| `G` | Cursor horizontal absolute | supported |
| `H` `f` | Cursor position | supported (origin mode aware) |
| `d` | Line position absolute | supported |
| `` ` `` | Horizontal position absolute | supported |
| `I` `Z` | Forward/backward tab | supported |
| `g` | Tab clear (TBC 0/3) | supported |
| `J` | Erase in display (0/1/2/3) | supported (`3` clears scrollback) |
| `K` | Erase in line (0/1/2) | supported |
| `X` | Erase characters | supported |
| `@`, `P` | Insert/delete characters | supported |
| `L`, `M` | Insert/delete lines | supported (inside scroll region) |
| `S`, `T` | Scroll up/down | supported |
| `r` | Set scroll region (DECSTBM) | supported |
| `m` | SGR | supported (see below) |
| `h` / `l` | Set/reset modes | supported for the modes below |
| `s` / `u` | Save/restore cursor (ANSI) | supported |
| `n` | Device status report | supported (`5`, `6`) |
| `c` | Device attributes | partial (replies as VT102: `ESC[?6c`) |

### Modes (`DECSET`/`DECRST`, private `?`)

| Mode | Meaning | Status |
|---|---|---|
| 1 | Application cursor keys | supported (`au-input` key encoding) |
| 6 | Origin mode | supported |
| 7 | Autowrap (DECAWM) | supported |
| 12 | Cursor blink | supported (530 ms phase, reset on input/output; `general.cursor_blink = false` disables blinking) |
| 25 | Cursor visible | supported |
| 47, 1047 | Alternate screen | supported |
| 1049 | Alternate screen + cursor save | supported |
| 1000, 1002, 1003 | Mouse reporting (press, drag, motion) | supported (`au-input` + `au-app` pointer mapping; legacy X10 bytes or SGR) |
| 1004 | Focus events | supported (`ESC[I` / `ESC[O`; loss also releases held mouse buttons first) |
| 1006 | SGR mouse encoding | supported |
| 2004 | Bracketed paste | supported (`au-input` paste encoding + Ctrl+Shift+V / Cmd+V / Shift+Insert) |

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
| 0, 2 | Window title | supported (stored per terminal and applied to the window title; temporarily replaced by the OSC 52 `ask` prompt) |
| 7 | Working directory | supported (stored raw as `file://…`) |
| 8 | Hyperlinks | supported (per-cell link with URI and optional `id`; hover shows pointer, Ctrl/Cmd+click opens only `http`/`https`/`mailto`) |
| 52 | Clipboard | supported with policy (`clipboard.osc52 = deny|allow|ask`, default deny; `--allow-osc52` forces allow); `ask` prompts via the window title (`y`/`Enter` allow, `n`/`Escape` deny); `c` maps to `CLIPBOARD`, `p`/`s` map to X11 `PRIMARY` (system clipboard fallback on other hosts), `q` unsupported; `?` queries answered, empty data clears; payload bounded (256 KiB decoded, 64 pending requests) |
| 10, 11 | Foreground/background color query | unsupported |

## Printing

| Feature | Status |
|---|---|
| ASCII | supported |
| Wide characters (CJK) | supported (wide cells are kept as intact pairs) |
| Combining marks | supported (attached to the preceding cell) |
| Grapheme clusters (emoji ZWJ sequences, flags, skin tones, variation selectors, combining marks) | supported (segmented with `unicode-segmentation`; one cell per cluster; color emoji render via an RGBA atlas; clusters split across reads are rejoined) |
| Grapheme cluster rendering | partial (each cluster is shaped as one run; complex multi-glyph clusters render their primary glyph) |
| DEC Special Graphics (line drawing) | supported |
| Background color erase (BCE) | supported for erase/insert/scroll |

## Resize

| Feature | Status |
|---|---|
| Primary screen reflow (soft-wrapped lines) | supported |
| Scrollback reflow | supported (rows move between screen and history) |
| Cursor anchoring when shrinking | supported for content above the cursor |
| Alternate screen | partial (clamped/expanded; apps redraw after the resize) |
| Wide characters across a rewrap boundary | supported (pairs never split) |

## Interaction (`au-app`)

| Feature | Status |
|---|---|
| Scrollback view | supported (wheel when mouse reporting is off; `PageUp`/`PageDown` page, `Shift`+arrows line, `Shift+Home`/`Shift+End` top/bottom; live cursor hidden while scrolled; input or new output snaps to the live bottom; alternate screen has no scrollback view) |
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

- `DECRQSS`, DCS payloads (currently consumed and ignored).
- OSC 10/11 color queries.
- Mouse-reporting override modifier for local selection, native Wayland
  primary selection without XWayland, kitty keyboard protocol (see
  Interaction).
