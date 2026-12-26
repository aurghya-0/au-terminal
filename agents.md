# agents.md

Instructions for AI coding agents (and humans) working in **au-terminal**.
`plan.md` is the roadmap and architecture source of truth. This file tells you *how* to work here.

---

## 1. What this project is

A cross-platform terminal emulator in Rust for **Windows, Linux and macOS**.
A Rust workspace of small crates with a **pure, headless terminal core** and platform code isolated at the edges.

> **Plan update hook:** After every piece of work, update `plan.md` to match
> reality — milestone status, scope, workspace layout and architecture notes.
> A task is not done while `plan.md` still describes the finished work as
> pending. If nothing in the plan changed, state that explicitly in the final
> response.

Local dev environment: Windows (ARM64), Rust stable installed with cross *targets* for macOS/Linux.
Cross-*compilation* still needs linkers/SDKs you may not have locally — treat CI as the authority for other OSes.

## 2. Prerequisites

- Rust stable (see `rust-toolchain.toml`; `cargo --version` should match).
- Windows: MSVC build tools (default `aarch64-pc-windows-msvc` toolchain).
- Linux: a Vulkan driver and X11/Wayland dev headers (for winit).
- macOS: Xcode command line tools.

## 3. Commands

```sh
cargo build --workspace                 # build everything
cargo run -p au                        # run the terminal
cargo test --workspace                  # all tests
cargo test -p au-core                  # just the terminal core
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo bench -p au-core                 # criterion benchmarks
cargo fuzz run parser                  # fuzz the parser (requires cargo-fuzz)
```

Snapshot fixtures:

```sh
# regenerate golden grid snapshots after an intentional VT behavior change
# (au-core uses insta; see crates/au-core/tests/fixtures.rs)
$env:INSTA_UPDATE = "always"; cargo test -p au-core   # PowerShell
INSTA_UPDATE=always cargo test -p au-core             # bash/zsh
```

CI runs fmt + clippy + test on Windows, Linux and macOS. Do not claim cross-platform success locally without at least `cargo check --target <triple>`.

---

## 4. Repo layout

```
crates/au          binary: CLI, config loading, bootstrap
crates/au-app      winit event loop, event dispatch, clipboard/hyperlink adapters
crates/au-core     PURE terminal state: grid, screens, scrollback, viewport, modes, selection, OSC 8/52
crates/au-pty      PTY + child process management (our own impl: Unix, ConPTY)
crates/au-render   wgpu renderer, glyph atlas, damage tracking, selection overlay
crates/au-text     font discovery, shaping, metrics, fallback
crates/au-input    key/mouse/paste/focus encoding (legacy VT; kitty later)
crates/au-config   TOML config, defaults, themes, hot reload
docs/              VT-SUPPORT.md, PLATFORMS.md, DECISIONS.md, DAILY-DRIVER.md
```

Dependency direction is one-way:

```
au → au-app → {au-core, au-render, au-input, au-config, au-pty}
au-render → {au-core, au-text}
au-input → au-core
au-pty → platform crates only
au-core → nothing platform-specific
```

---

## 5. Architecture rules (non-negotiable)

1. **`au-core` is pure.** No IO, no threads, no `cfg(windows)`, no winit/wgpu, no filesystem. It must be fully testable headlessly, on any host.
2. **Platform code lives only in `au-pty`** (and small, clearly marked spots in `au-app` such as the clipboard and URL-launcher adapters). Everywhere else is cross-platform. `au-pty` is our own implementation (`nix`/`libc` on Unix, `windows` crate for ConPTY) — do not pull in `portable-pty` or `winpty`.
3. **The UI thread never blocks.** No waiting on the PTY, disk, fonts or locks in the event loop. Bounded channels + `try_recv`/drain-per-frame.
4. **State changes go through the core API.** Renderer and app code read snapshots; they never mutate grid internals.
5. **The renderer is read-only** over `au-core` state. It owns no terminal semantics.
6. **Bounded memory everywhere.** PTY channel bounded, scrollback capped, atlas capped. No unbounded `Vec`s fed by untrusted output.
7. **Dependencies point inward.** A lower crate never depends on a higher one (see diagram above).

## 6. Coding conventions

- `rustfmt` defaults; `clippy -D warnings`; fix lints rather than `#[allow]`ing them silently. Allowed exceptions need a comment explaining why.
- Errors: `thiserror` in library crates, `anyhow` only in `au` (binary) and tests.
- Logging via `tracing`; **no `println!`/`eprintln!`** in library code.
- No `unsafe` outside `au-pty` platform modules (workspace lints enforce `unsafe_code = "deny"`; the pty crate opts in with a comment per block).
- Prefer small modules with doc comments; public items get `///` docs.
- Keep `winit`/`wgpu` types out of `au-core` signatures.

## 7. Testing requirements

- **Every terminal behavior change needs a fixture test.** Add `crates/au-core/tests/fixtures/<name>.vtt` with input bytes and the expected grid; snapshots are checked in.
- Interaction/copy/selection/clipboard helpers are unit-tested in `crates/au-core/tests/interaction.rs` and the owning crate (e.g. `au-app` shortcut and URI-policy tests); update `docs/DAILY-DRIVER.md` when manual OS checks change.
- Wide chars, combining marks, alt screen and resize/reflow changes need dedicated fixtures.
- New escape sequences: update `docs/VT-SUPPORT.md` (status: supported / partial / unsupported).
- Parser changes must keep the `cargo fuzz` target green and add proptest cases if invariants changed.
- Platform-specific tests are `#[cfg]`-gated; don't delete a Unix test to make Windows green.
- Bug fixes start with a failing test that reproduces the bug.

## 8. Dependency policy

- The project is licensed **MIT OR Apache-2.0**; new dependencies must be license-compatible.
- Allowed licenses: MIT, Apache-2.0, BSD, ISC, MPL-2.0 (ask first for MPL). **No GPL/AGPL.**
- Justify every new dependency in the PR description; prefer std or a few lines of code.
- Pin `winit`/`wgpu`/`cosmic-text` majors; upgrade them in dedicated commits.
- Never edit `Cargo.lock` by hand.

## 9. Performance rules

- Hot paths (parser, grid writes, glyph cache lookups) must not allocate per byte/cell. Profile before optimizing (`cargo bench`).
- Any change touching per-frame work should be checked against the plan's performance targets (§9 of `plan.md`).

## 10. Commit & PR practice

- Commit after every code change; leave no completed code change uncommitted.
- Do not push until the user explicitly says "Push upstream".
- Small, focused commits: `feat:`, `fix:`, `perf:`, `test:`, `docs:`, `refactor:`, `chore:`.
- One logical change per commit; tests with the behavior.
- PR description: what changed, why, which OSes verified, and links to fixtures.

## 11. Definition of done

- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` pass.
- New behavior covered by tests (fixture for VT, unit test otherwise).
- `docs/` updated when behavior or platform quirks change; interaction/OS-facing changes update `docs/DAILY-DRIVER.md` manual checks.
- `plan.md` updated after every piece of work (milestone status, scope,
  layout or decisions), with rationale in `docs/DECISIONS.md`; `agents.md`
  kept in sync with structure/test workflow changes.

## 12. Where to find things

| Need | Location |
|---|---|
| Roadmap, milestones, perf targets | `plan.md` |
| Supported escape sequences | `docs/VT-SUPPORT.md` |
| OS-specific quirks (ConPTY, IME, Wayland, clipboard/hyperlinks) | `docs/PLATFORMS.md` |
| Manual per-OS daily-driver checks | `docs/DAILY-DRIVER.md` |
| Why a decision was made | `docs/DECISIONS.md` |
| Terminal state & tests | `crates/au-core` |
| PTY / process spawning | `crates/au-pty` |
| Rendering / atlas | `crates/au-render`, `crates/au-text` |
