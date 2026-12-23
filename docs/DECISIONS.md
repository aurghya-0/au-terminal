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
