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

**Consequences:** `Session::drop` kills the process tree before handles
close. On Windows the tree is a kill-on-close job object; on Unix the child is
a session leader and gets a group SIGKILL.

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
no ligatures, no color emoji, no blink.

**Why:** Keeps the dependency direction intact (`au-render → {au-core,
au-text}`), and the glyph cache means the expensive shaping path runs once per
distinct cluster.

**Alternatives:** shaping whole rows per frame (rejected: cache misses on
every scroll); rasterizing with swash directly and skipping cosmic-text
(rejected: loses fallback and complex-script shaping).

