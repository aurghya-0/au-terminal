//! PTY and child-process management for au-terminal.
//!
//! This is the only crate that contains platform-specific code: `openpty`
//! and `fork`/`exec` on Unix, `ConPTY` on Windows.
//!
//! The public surface is deliberately small:
//!
//! - [`Session::spawn`] starts a shell (or any command) attached to a pseudo
//!   terminal and hands back a [`Session`].
//! - [`Session::take_reader`] moves the output side out so it can be drained
//!   on a background thread, e.g. with [`spawn_reader`].
//! - [`Session::write_all`] / [`Session::resize`] feed input and window size
//!   back to the terminal, and [`Child`] observes the process.
//!
//! Dropping a [`Session`] kills any still-live process tree and releases
//! every handle.

// This crate is the one place allowed to call platform APIs. Each `unsafe`
// block documents why it is sound.
#![allow(unsafe_code)]

mod command;
mod pty;
mod reader;

#[cfg(unix)]
#[path = "unix.rs"]
pub(crate) mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
pub(crate) mod platform;

pub use command::{ShellCommand, default_shell};
pub use pty::{Child, ExitStatus, PtyInput, PtyReader, PtySize, Session};
pub use reader::{DEFAULT_CAPACITY, spawn_reader, spawn_reader_notifying};
