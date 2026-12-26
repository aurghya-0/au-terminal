# Manual daily-driver checklist

Run through this list on each OS before calling a milestone done. The VT core
behavior is covered by automated fixture/unit tests; this checklist covers
window integration, input, clipboard, rendering and platform quirks that only
appear in a live session.

Suggestions are written for an interactive shell; adapt commands to the OS
(PowerShell on Windows, `sh`/`zsh`/bash on Unix). Record date, OS, display
server/terminal host and pass/fail notes per platform.

## Platform status (last manual pass)

| Platform | Last checked | Notes |
|---|---|---|
| Windows 11 ARM64 | 2026-12-25 (partial) | Core render, scrollback (`PageUp`, wheel, `Shift+End`), selection highlight/copy, paste, OSC 52 policies, OSC 8 rendering, M5 config/CLI/hot-reload, focus reporting (1004 focus in/out + held-button release on focus loss), and keyboard-driven tabs/multiple windows (tab bar rendering, new/switch/close tab, independent tab output/scrollback preserved, new window, closing last tab/window) verified; remaining mouse-reporting matrix (drag/wheel/legacy), tab-bar click, double/triple click, hover/Ctrl-click launch, IME, DPI moved monitors |
| Linux (X11 + Wayland) | Not yet run | CI compile/tests only so far |
| macOS | Not yet run | CI compile/tests only so far |

## Shared checklist

### Launch, shell and basics
- [ ] Window opens, shell prompt appears, cursor is visible and blinks on a
      530 ms phase; typing resets the blink phase.
- [ ] Shell auto-detection picks the expected shell (`pwsh` → Windows
      PowerShell → `cmd.exe` on Windows; `$SHELL` → `/bin/sh` on Unix).
- [ ] `echo hello` / `Write-Output hello` echoes and runs; Enter, Backspace,
      Tab and Ctrl+C work.
- [ ] Arrows/Home/End/Insert/Delete/PageUp/PageDown work in the shell prompt
      and in an alternate-screen app (`vim`, `less` or `vi`).
- [ ] F1–F12 and modified arrows/Home/End/F-keys send legacy sequences;
      Super/Logo shortcuts are left to the OS.
- [ ] `clear`/`cls` clears; `git log --color` / `ls --color` colors render
      correctly; truecolor sample text (e.g. `printf '\e[38;2;255;80;40mTRUECOLOR\e[0m'`)
      matches expected hues.
- [ ] Wide CJK and emoji render and align (box-drawing/line-drawing output is
      intact); no clipped descenders/underlines.
- [ ] Emitting OSC 0/2 updates the window title; shell exit replaces it with
      an exit status title.
- [ ] The window/taskbar icon shows the gold `au` tile from
      `assets/icon-256.png` on Windows/X11 and after opening additional
      windows; Wayland and macOS bundle/desktop icons are verified with M7
      packaging.
- [ ] Resize the window: grid reflows, cursor stays visible, wide glyphs are
      not split, custom tab stops survive reflow, and the prompt remains
      usable. Move the window between monitors with different scaling
      (100%/125%/150%) and verify font/cell size follows.

 ### Tabs and windows
- [x] Tab bar occupies the top row and shows one segment per tab with its
      index and title; the active segment is highlighted and clipped titles
      do not overlap adjacent tabs; the window title follows the active tab.
- [x] `Ctrl+Shift+T` / `Cmd+T` opens a new tab and switches to it; each tab
      runs an independent shell session and typing in one does not affect the
      other (verified on Windows with two PowerShell tabs).
- [x] `Ctrl+Shift+W` / `Cmd+W` closes the active tab; another tab becomes
      active with its screen and scrollback intact; closing the last tab
      closes the window.
- [x] `Ctrl+Tab` / `Ctrl+Shift+Tab` (also `Ctrl+PageDown`/`PageUp` and
      `Cmd+Shift+]` / `[`) cycles tabs and wraps around.
- [x] `Ctrl+Shift+N` / `Cmd+N` opens a second window with its own tab bar and
      session; closing one window leaves the other running; closing the final
      window exits and reaps all shells.
- [ ] Click a tab segment to switch tabs; middle/right clicks and wheel over
      the tab bar do not reach the terminal or panes; the pointer becomes a
      hand over the tab bar.
- [ ] Output and OSC title changes in a background tab keep draining, update
      its tab label and are present when switching to it; an exited background
      tab keeps its exit title and final output.
- [ ] Resize the window or change font/DPI while multiple tabs exist, then
      switch tabs: every tab (including hidden ones) has the same grid and pty
      size and reflows correctly.
- [ ] An OSC 52 `ask` prompt in one tab only captures keys while that tab is
      active; switching away and back restores the prompt title; IME preedit
      clears on tab switch.
- [ ] With mouse reporting enabled, chrome clicks (tab bar) do not send
      terminal mouse events, including a release after a tab-bar click;
      terminal drag-selection crossing into the tab bar clamps to row 0.

### Configuration and hot reload
- [x] Create/edit the config file (or edit a theme file referenced by
      `theme = ...`) while `au` is running: changing `[colors]`, `font.size`,
      `font.family`, `general.cursor_blink` or `general.wheel_scroll_lines`
      updates the running window without restarting; changing `theme` to
      another file re-arms the watch and applies the new file.
- [x] Changing `clipboard.osc52` live switches `deny`/`allow`/`ask` behavior;
      if an `ask` prompt is pending when the policy changes to `allow`/`deny`,
      it resolves accordingly (and restores the title).
- [x] An invalid save (bad TOML, unknown key, invalid color, missing theme
      file) logs a warning naming the file/field and keeps the previous
      configuration; fixing the file applies without restart.
- [x] Creating a config file/directory that did not exist at launch is picked
      up; deleting the default config reverts to defaults, deleting an
      explicit `--config` file keeps the current config until recreated.
- [x] CLI overrides (`--shell`, `--working-dir`, `--allow-osc52`) still win
      after a hot reload.
- [x] Live font/theme changes reflow grid and PTY correctly and keep the
      cursor and pointer state sane.
- [x] Editing `general.shell`, `general.working_directory` or `general.scrollback`
      takes effect on the next launch (current session unchanged).

### Scrollback view
- [ ] Generate more than one screen of output (`1..200` loop or `seq 1 200`).
- [ ] Mouse wheel scrolls up through history and back down to the prompt when
      mouse reporting is off; the cursor is hidden while scrolled back.
- [ ] `PageUp`/`PageDown` scroll a page; `Shift+Up`/`Shift+Down` scroll one
      line; `Shift+Home` reaches the top; `Shift+End` reaches the bottom.
- [ ] Typing a key or pasting text snaps back to the live bottom (the key
      still reaches the shell); new output also snaps to the bottom.
- [ ] Scrollback stops at the oldest line and at the live bottom; configured
      cap (default 10,000 lines) is respected; `ESC[3J` clears history.
- [ ] On the alternate screen (`vim`/`less`) wheel and `PageUp`/`PageDown` go
      to the application, not the scrollback; leaving it restores the primary
      screen and its scrollback.

### Selection, copy and paste
- [ ] Drag selects from first cell to current cell across multiple lines;
      dragging backwards selects the same range; selection highlight covers
      full rows between endpoints and clips to the endpoints.
- [ ] Selection of a wide character (CJK/emoji) includes the whole glyph;
      copying yields the character once without split halves.
- [ ] Soft-wrapped long lines copy without inserted newlines; hard line
      breaks copy as newlines; trailing spaces are trimmed.
- [ ] Double-click selects a word/URL (whitespace-delimited); dragging after
      double-click extends by word; triple-click selects the whole line;
      dragging after triple-click extends by line.
- [ ] `Shift`+click extends the active selection; plain single click clears
      it; double/triple-click selection remains until cleared.
- [ ] `Ctrl+Shift+C` / `Cmd+C` / `Ctrl+Insert` copies the selection; pasting
      the clipboard matches the selected text.
- [ ] `Ctrl+Shift+V` / `Cmd+V` / `Shift+Insert` pastes clipboard text into the
      shell; multiline paste arrives with bracketed paste markers when mode
      2004 is enabled (try `cat -v` on Unix or a small mode-2004 probe); an app
      without 2004 receives plain text.
- [ ] Copy while scrolled back works; selection stays attached to the lines
      while new output arrives (and clears if those lines are evicted).
- [ ] Resizing or switching to the alternate screen clears the selection.

### OSC 8 hyperlinks
- [ ] Emit a link, e.g.
      `printf '\e]8;;https://example.com\e\\example\e]8;;\e\\\n'` (PowerShell:
      `[Console]::Write("`e]8;;https://example.com`e\example`e]8;;`e\`n")`).
- [ ] Hovering the link changes the pointer to a hand/pointer; moving off
      restores the default cursor; hovering a scrolled-back link works.
- [ ] `Ctrl`/`Cmd`+click opens the URI in the default browser; plain click
      does not open it (click selects/loses selection as usual); dragging
      over a link selects text instead of opening.
- [ ] A link with only `http`, `https` or `mailto` opens; `file:`, `javascript:`
      and other schemes are refused (warning logged, no launcher).
- [ ] Links survive SGR resets, scrolling, and window resize/reflow.

### OSC 52 clipboard policy
- [ ] With the default `deny` policy (no config and no `--allow-osc52`),
      emitting `OSC 52 ; c ; <base64>` does not change the system clipboard,
      and an `OSC 52 ; c ; ?` query produces no reply.
- [ ] With `--allow-osc52` or `clipboard.osc52 = "allow"`, set updates the
      clipboard; query reply returns the clipboard base64 to the app (verify
      with a small TTY probe or another terminal).
- [ ] With `clipboard.osc52 = "ask"`, a request sets the window title to a
      y/n prompt; `y`/`Enter` applies it (including query replies) and
      `n`/`Escape` denies it without changing the clipboard. Other keys are
      ignored while the prompt is open and requests arriving meanwhile are
      denied.
- [ ] Empty payload clears the clipboard (when allowed); invalid base64 and
      payloads over 256 KiB are ignored without hanging or growing memory.
- [ ] Clipboard unavailable/failure (e.g. headless session) logs a warning and
      does not crash.

### Mouse and focus reporting
- [ ] An app enabling mode 1000/1002/1003 + 1006 receives press, drag and
      motion events with correct 1-based cell coordinates and SGR bytes
      (test with `vttest` or a small mouse probe).
- [ ] Legacy (non-SGR) mouse bytes are sent when 1006 is off; coordinates
      beyond byte range clamp safely.
- [ ] Wheel reports `WheelUp`/`WheelDown` to reporting apps instead of
      scrolling scrollback; after the app disables mouse mode, selection and
      scrollback work again.
- [x] Mode 1004 focus events send `ESC[I` / `ESC[O` on focus change; losing
      focus releases held mouse buttons/drag state.
- [ ] Pointer coordinates stay correct after window margins, DPI scaling and
      scrolling back (scrollback rows are not reported as screen cells).

### Exit and cleanup
- [ ] Closing the window (and `exit` in the shell) terminates the shell's
      whole child process tree; no orphan shell/child processes remain.
- [ ] Killing the app while a child is running leaves no leaked processes or
      handles/fds.
- [ ] `--trace` prints `frame presented` timing lines; `--log-level` filters
      stderr output (`error`..`trace`).
- [ ] `--help` prints usage and exits 0; `--version` prints the version;
      unknown flags/missing values print a message and exit 2.
- [ ] `--config`, `--shell` and `--working-dir` override the config file /
      defaults. An invalid config prints a friendly error naming the file and
      field, then the terminal still starts with defaults.

## OS-specific notes

### Windows
- [ ] ConPTY: resize during alternate-screen apps; no duplicate/garbled text
      or stuck cursor after resize.
- [ ] Clipboard works from an interactive desktop session; headless/CI
      sessions log a warning instead of failing.
- [ ] OSC 8 launcher uses `rundll32 url.dll,FileProtocolHandler` (no `cmd.exe`
      window flash, no metacharacter execution); verify with a URI containing
      `&`/`;`/`%` characters (they must be ignored/rejected if unsafe).
- [ ] Switch to a CJK/Japanese/Korean IME and compose text: preedit appears
      inline at the cursor, underlined, with the IME cursor range reversed and
      no normal block cursor; the candidate window should follow the cursor
      cell. Commit sends the text to the shell; Escape cancels cleanly and
      restores the cells under the preedit.
- [ ] Windows Terminal/ConPTY host doesn't leak output to the parent console
      when launched from a terminal or IDE.

### Linux
- [ ] Run once under X11 and once under Wayland/XWayland; on Wayland test
      fractional scaling at 125%, 150% and 175%: text is crisp, cell metrics
      stay aligned, pointer cells and the IME cursor rectangle match, and
      resizing or moving between outputs reflows without stale glyphs or a
      mismatched intermediate PTY size.
- [ ] Clipboard and primary selection via `arboard` on X11; under native
      Wayland note whether they work through XWayland (Wayland data-control
      remains unimplemented).
- [ ] X11 primary selection: selecting terminal text updates `PRIMARY`
      (verify with `xclip -o -selection primary` or middle-click paste in
      another X11 app); selecting in another X11 app and middle-clicking in
      au pastes it with bracketed-paste handling when mode 2004 is active,
      while mouse-reporting apps receive middle-click events instead. With
      `clipboard.osc52 = "allow"`, OSC 52 `p`/`s` set and query `PRIMARY`
      while `c` uses `CLIPBOARD`; `ask` still prompts for every target.
- [ ] `xdg-open` opens OSC 8 links; missing `xdg-open` logs a warning.
- [ ] Verify process cleanup after closing the window and after killing the
      app (no zombies/leaked children).
- [ ] Font discovery respects system fonts; fallback for CJK/emoji works.

### macOS
- [ ] `Cmd+C` / `Cmd+V` and `Cmd`+click on links work; `Ctrl+Shift` variants
      also work for non-Mac keyboards.
- [ ] `open` opens OSC 8 links.
- [ ] AppKit/Cmd+Q/window close behavior quits cleanly.
- [ ] Option-as-Meta: with `general.option_as_meta = "none"` (default),
      Option composes characters/dead keys; with `"left"`/`"right"`/`"both"`
      the selected Option key acts as Meta (`ESC` prefix, e.g. Option+B on
      `bash`/`zsh` moves back a word); changing the value reloads live.
- [ ] Dead keys (e.g. Option+E then E on a US layout) compose `é` and show
      preedit while pending.
- [ ] Retina scaling and moving between Retina/non-Retina displays re-measure
      fonts and rebuild the grid.
- [ ] Verify shell uses `$SHELL` (zsh) and job cleanup kills child process
      trees.
