# Whole-repo audit (2026-12-26)

One-shot quality audit of the repository. Findings only; no code changed.

## What this repo does

`au-terminal` is a cross-platform terminal emulator in Rust. `au-core` parses
terminal escape sequences and keeps the screen grid, scrollback and selection;
`au-pty`, `au-render`, `au-text` and `au-config` wrap PTYs, GPU drawing, fonts
and TOML config; `au-app` runs the windows and tabs.

Assumed load: one desktop user with a few tabs and windows, normal
shell/editor output, plus untrusted bytes from remote programs over SSH or
local files. It is not a multi-user server, but the terminal core must survive
hostile PTY output.

## Must fix

1. **Resizing duplicates scrollback history** (`crates/au-core/src/terminal.rs:373-376`, `:422-427`)
   - **What this is:** On resize, the terminal joins scrollback and the live screen into one list, rewraps it, and pushes the overflow back into scrollback.
   - **Problem:** The old scrollback is never cleared after its rows are copied into the working list. A 5×2 terminal holding `abcdefghijklmno` has scrollback row `abcde`; resizing to 10×2 leaves `abcde` in scrollback while the live screen row also shows `abcdefghij`. Every resize with history duplicates rows.
   - **Fix:** Clear `self.scrollback` after copying its rows into `all`, before pushing reflowed overflow back. Selection is already cleared in `resize`. Add a resize-with-scrollback fixture.
   - **If we skip it:** Normal window resizing corrupts history; old lines appear twice and real history is evicted early.

2. **Resizing loses pending wrap and makes the next key overwrite text** (`crates/au-core/src/terminal.rs:369-370`, `:402-405`, `:430-436`; `crates/au-core/src/screen.rs:353-380`)
   - **What this is:** When the cursor reaches the right edge, `wrap_pending` remembers that the next character must start a new row. Reflow recomputes the cursor from the column only and `set_content` forces `wrap_pending = false`.
   - **Problem:** A 5×2 terminal with `abcde` at the cursor, resized to 5×3, then typing `X` produces `abcdX`: the cursor sits on `e` instead of after it. The next keystroke replaces the last character.
   - **Fix:** Include pending wrap in the reflow cursor offset (`col + 1`) and let `layout_line`/`set_content` carry the pending-wrap flag when the cursor lands at the end of a full row. Add a fixture for resize at the right margin.
   - **If we skip it:** Typing after any resize while the prompt is at the right margin overwrites the last character.

3. **Truecolor SGR is corrupted when another attribute follows it** (`crates/au-core/src/terminal.rs:715-727`, `:1169-1195`)
   - **What this is:** SGR `38;2;r;g;b` sets a 24-bit foreground color. The semicolon handler passes the entire remaining parameter list to `apply_extended_color`, which treats five or more values as the colon form with a color-space slot.
   - **Problem:** `ESC[38;2;255;0;0;1m` (red plus bold) was reproduced giving foreground `Rgb(0,0,1)` instead of `Rgb(255,0,0)`. Any trailing SGR code in the same escape sequence changes the color.
   - **Fix:** In the semicolon branch pass at most the next four values to `apply_extended_color`; keep the colorspace-slot rule for colon subparameters only. Add a test with a trailing attribute.
   - **If we skip it:** Colored prompts, diffs and logs show wrong colors whenever color and another attribute share one sequence.

4. **Multi-line scroll-up drops lines that should enter scrollback** (`crates/au-core/src/screen.rs:897-922`; `crates/au-core/src/terminal.rs:1037-1040`)
   - **What this is:** `CSI Ps S` scrolls the screen up by Ps lines. Each row leaving the top of the full screen should go into scrollback.
   - **Problem:** `scroll_up` captures only the first leaving row before its loop and returns one `Option<Row>`. Reproduced with a 4×2 terminal and `CSI 2 S`: two rows left the screen but scrollback grew by only one, so one row of content was lost.
   - **Fix:** Return every leaving row from `scroll_up` (for example a `Vec<Row>`) and push each one to scrollback. Update the line-feed call site and add a fixture.
   - **If we skip it:** Apps or clear routines using `S` permanently erase scrollback content.

5. **Combining marks can grow one cell without limit** (`crates/au-core/src/screen.rs:783-862`; `crates/au-core/src/cell.rs:235-243`)
   - **What this is:** A grapheme cluster (a base character plus its combining marks) is stored in one cell; trailing marks live in `cell.extra`. `try_extend_previous` rebuilds the whole cluster string to check whether a new chunk still forms one cluster.
   - **Problem:** A stream of `e` followed by `U+0301` marks grows `cell.extra` forever, and each chunk copies the whole string (quadratic time). My probe fed 10,000 marks and got a 20,000-byte `extra` on one cell; repeating this exhausts memory.
   - **Fix:** Cap the cluster length or `extra` size (for example a few dozen bytes), drop or replace marks past the cap, and stop building joined strings once the cap is reached. Add a bounded-memory test.
   - **If we skip it:** A remote program can freeze or exhaust the terminal with a tiny amount of output.

6. **The parser has no bound on OSC length** (`Cargo.toml:47`; `crates/au-core/src/terminal.rs:73`)
   - **What this is:** An OSC is a control string used for titles, links and clipboard requests. `vte` buffers the whole OSC before handing it to our code.
   - **Problem:** `vte` 0.15 uses an unbounded `Vec` for OSC bytes under its default `std` feature; the size check only exists in its `no_std` mode. Sending `ESC ] 0 ;` followed by megabytes without a terminator grows parser memory indefinitely, before our own OSC limits run.
   - **Fix:** Use `vte` without `std` and choose an explicit bounded OSC buffer (at least about 350 kB to keep the 256 KiB clipboard limit; box the parser if its inline buffer is too large for the stack), or pre-filter OSC bytes with a bound. Add a multi-megabyte unterminated-OSC test.
   - **If we skip it:** Untrusted output can exhaust memory without completing a single escape sequence.

7. **The UI thread can loop forever draining PTY output** (`crates/au-app/src/window.rs:111-140`; `crates/au-app/src/lib.rs:305-325`)
   - **What this is:** Each output wake calls `drain_pending`, which keeps reading from a bounded channel until it is empty.
   - **Problem:** Under sustained output (`yes`, a log flood), the reader thread keeps the channel non-empty, so `drain_pending` never returns. The event loop cannot process keys, redraws or window close, and every relayed chunk queues another wake event.
   - **Fix:** Drain at most a fixed number of chunks (or bytes) per call; if data remains, arrange one follow-up wake so winit runs other events between batches.
   - **If we skip it:** A continuously writing program freezes the terminal UI and Ctrl+C/close stop responding.

8. **The UI thread blocks on PTY writes** (`crates/au-app/src/window.rs:86-105`, `:126-130`, `:453-469`)
   - **What this is:** Keyboard input, paste and terminal query replies call `write_all` on the PTY master directly from the UI thread.
   - **Problem:** PTY writes are blocking. If the child does not read stdin and the kernel pipe buffer fills, `write_all` stalls the event loop. Pasting a few kilobytes into `sleep 60`, or an app emitting many DSR queries while not reading responses, reproduces the wait.
   - **Fix:** Move PTY writes to a dedicated writer thread (or non-blocking writes with a pending buffer and writable-event handling) fed by a bounded queue; the UI thread must only enqueue bytes.
   - **If we skip it:** One non-reading program or a large paste freezes the whole window until the child reads or exits.

9. **Private CSI sequences are executed as normal commands** (`crates/au-core/src/terminal.rs:965-1067`)
   - **What this is:** CSI sequences may carry a private marker such as `>` or `?` for extensions. `csi_dispatch` reads the marker but most action arms ignore it, including `m` (SGR), `J` (erase), `r` (scroll region), `s`/`u`.
   - **Problem:** `ESC[>4;2m` (xterm modifyOtherKeys) was reproduced turning the current pen underlined and dim, so the next text changes. `ESC[?2J` (selective erase) runs a normal screen erase instead of being ignored.
   - **Fix:** Run standard actions only when `private.is_none()`, keeping explicit allowed arms (`? h/l`, `? c`, `! p`, `* y`). Add tests proving `>4;2m` leaves the pen unchanged and `?2J` does not clear the screen.
   - **If we skip it:** Programs probing xterm extensions silently alter colors, attributes or screen contents.

10. **Clearing scrollback with ED 3 leaves a stale selection highlight** (`crates/au-core/src/terminal.rs:1023-1029`; `crates/au-core/src/screen.rs:1051-1077`)
    - **What this is:** `ESC[3J` clears saved scrollback; the handler also clears the current selection and resets scroll offset directly.
    - **Problem:** `erase_display(3)` marks no row damaged. If the view is already at the bottom, `advance`'s `scroll_to_bottom` is a no-op, so the selection disappears from state but cached GPU rows still show its highlight. My probe confirmed empty, non-full damage after ED3 with an active selection.
    - **Fix:** Mark the active screen damaged when ED3 clears a selection (or route it through `clear_selection`).
    - **If we skip it:** The highlight remains drawn until unrelated output or cursor movement happens to repaint those rows.

11. **Mouse release reported after a tab-bar click without a press** (`crates/au-app/src/lib.rs:584-607`; `crates/au-app/src/window.rs:816-842`)
    - **What this is:** Tab-bar clicks are consumed by the terminal UI; other mouse presses go to `WindowState`, which records them and reports them to apps with mouse reporting enabled.
    - **Problem:** A left press on the tab bar switches tab and returns before recording the button. Releasing over the grid then calls `WindowState::handle_mouse_input` with `Released`, which sends a Release to the new active tab's app with no matching Press. Consumed non-left clicks have the same issue.
    - **Fix:** Ignore a release when the matching `mouse_pressed` flag was not previously true, or record presses consumed by the tab bar so their release stays swallowed.
    - **If we skip it:** Full-screen apps using mouse reporting can see orphan releases after switching tabs and get stuck in drag or selection state.

12. **Resizing resets custom tab stops** (`crates/au-core/src/screen.rs:353-378`)
    - **What this is:** Programs set tab stops with HTS/TBC. Every primary resize runs through `Terminal::reflow_primary` → `Screen::set_content`.
    - **Problem:** `set_content` replaces `self.tabs` with `default_tabs(cols)`. A stop set at column 4 is lost on any resize, even a row-only resize, and the next Tab jumps to column 8.
    - **Fix:** Preserve existing stops and extend them with defaults for new columns, like `Screen::resize` already does.
    - **If we skip it:** Tabbed output in editors or custom layouts changes position after the user resizes the window.

13. **Unix PTY can signal an unrelated process after the child was reaped** (`crates/au-pty/src/unix.rs:113-137`; `crates/au-pty/src/pty.rs:106-112`)
    - **What this is:** `try_wait` reaps the shell and sets `reaped = true`, but `kill` still calls `killpg`/`kill` using the stored PID. Dropping a session always calls `child.kill()`.
    - **Problem:** The app polls `try_wait` to detect exit, then drops the session. On Unix the PID is already free for reuse, so the drop-time SIGKILL can hit a new unrelated process or process group with the same ID.
    - **Fix:** Do not signal a reaped PID; if background jobs must be cleaned up, signal the group before reaping (or keep a separate live-group handle) and clear the stored PID after reaping.
    - **If we skip it:** Under PID reuse this kills an unrelated process; the window is small but the effect is severe.

14. **Font glyph cache grows forever because atlas eviction does not clear it** (`crates/au-text/src/lib.rs:80`, `:162-172`; `crates/au-render/src/lib.rs:822-827`)
    - **What this is:** `FontSystem` caches each distinct shaped character cluster and style, including its bitmap and `None` results. The renderer's atlas eviction clears only its own maps and resets the GPU textures.
    - **Problem:** Distinct clusters such as `e` with different pairs of combining marks still create new cache keys after the atlas fills; the keys and bitmaps remain in `FontSystem.cache` until font size or family changes. The renderer's atlas eviction does not reclaim them.
    - **Fix:** Add a `FontSystem::clear_cache` called from `Renderer::evict_glyph_caches`, and avoid caching `None` results (or bound the cache).
    - **If we skip it:** A long session displaying varied combining sequences grows renderer memory without limit.

## Should fix

15. **Unix child calls `execvp` after `fork` in a multithreaded process** (`crates/au-pty/src/unix.rs:148-190`)
    - **What this is:** After `forkpty`, the child branch may only use async-signal-safe calls before `exec`. `execvp` searches `PATH` and can allocate or take locks.
    - **Problem:** The app also runs PTY reader threads, the config watcher and wgpu threads. If another thread holds the allocator lock at fork time, the child can deadlock inside `execvp` and a new tab hangs.
    - **Fix:** Resolve the executable path in the parent and call `execve`/`execv` directly, or use `posix_spawn`; keep the child branch to syscalls only.
    - **If we skip it:** A new tab or window can occasionally hang with no error.

16. **Tests and fuzzing miss the cases that carry these bugs** (`crates/au-core/tests/fixtures.rs:116-138`, `crates/au-core/tests/invariants.rs:8-13`, `fuzz/fuzz_targets/parser.rs:12-30`)
    - **What this is:** Fixtures reflow only from an empty scrollback with no pending wrap; the SGR fixture puts `48;2` last; property tests and libFuzzer use small inputs.
    - **Problem:** None of findings 1–6, 9 or 10 fail the current suite. The fuzz target never feeds a large unterminated OSC or a long combining-mark stream, so unbounded growth ships silently.
    - **Fix:** Add fixtures for resize-with-scrollback, pending-wrap resize, multi-line `S`, trailing SGR attributes, private CSI, and tests asserting bounded cell/OSC memory; give fuzzing enough input length and invariants to catch growth.
    - **If we skip it:** The same bugs will be reintroduced without a red test.

17. **Dead helpers, duplicate constants and an unused dependency** (`crates/au-text/Cargo.toml:11`, `Cargo.toml:36`, `crates/au-core/src/selection.rs:56`, `crates/au-core/src/terminal.rs:20`, `crates/au-core/src/scrollback.rs:50`, `crates/au-app/src/open.rs:9`)
    - **What this is:** `au-text` imports `fontdb` through `cosmic-text`'s re-export, so its direct `fontdb` dependency is unused. `Selection::is_collapsed`, `Scrollback::is_empty` and `au-core::DEFAULT_SCROLLBACK` have no callers in the workspace. `open.rs` repeats the 2048-byte URI cap that `au-core` has privately.
    - **Problem:** Unused code and a direct dependency add maintenance and build surface; two copies of the URI limit can drift so the opener accepts or rejects different lengths than the terminal stores.
    - **Fix:** Remove the dead helpers and the direct `fontdb` dependency/workspace entry; expose and reuse one URI-limit constant from `au-core`.
    - **If we skip it:** Extra code remains to be read and tested, and a future cap change can silently break link handling.

18. **`App` and `WindowState` mix unrelated jobs and hide untested dispatch** (`crates/au-app/src/lib.rs:103-132`, `:305-345`, `:521-612`; `crates/au-app/src/window.rs:220-330`)
    - **What this is:** `App` combines config watching/reload, clipboard prompt policy, window/tab lifecycle and input routing; `WindowState` combines renderer sync, IME, selection, pointer state and mouse reporting.
    - **Problem:** Decisions behind findings 7, 8 and 11 live deep in these giant methods, and they cannot be tested without constructing a real winit window and renderer. The recent bugs sit in exactly those untested paths.
    - **Fix:** Extract only pure decisions: a bounded-drain step, mouse press/release filtering and tab routing, and config reload into their own small module/functions. Keep winit/GPU wiring thin.
    - **If we skip it:** Future input and event-loop fixes will stay hard to test and easy to break.

## Nice to have

19. **SGR allocates vectors in the parser hot path** (`crates/au-core/src/terminal.rs:688`, `:722-725`)
    - **What this is:** Every SGR sequence collects all parameter groups into a `Vec`, and semicolon colors collect the remaining parameters into another `Vec`.
    - **Problem:** Color-heavy output (`ls --color`, progress bars) allocates twice per SGR sequence, despite the project rule that hot parser paths should not allocate per byte or cell.
    - **Fix:** Walk `Params` directly with an index/iterator, or reuse a small scratch buffer on `Terminal`.
    - **If we skip it:** Only allocator churn today; it matters most under high-throughput colored output.

Two smaller items were left out.

Verdict: Fix the resize/reflow bugs and the unbounded-input paths first. Normal resizing already corrupts scrollback, and untrusted output can exhaust memory or freeze the UI.

Lean: -12 lines, -1 dependency possible.

Not checked: full `docs/DECISIONS.md`, `docs/PLATFORMS.md`, `docs/DAILY-DRIVER.md` and `Cargo.lock`; live Windows/Linux/macOS GUI, GPU, IME and ConPTY runs; performance benchmarks. No `cargo test`/clippy was run because the audit changes nothing; a throwaway headless probe against `au-core` confirmed findings 1–5, 9 and 10 and was removed.
