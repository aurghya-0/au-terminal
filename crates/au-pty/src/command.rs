//! The command to run inside the pty and platform shell detection.

use std::path::PathBuf;

/// A command to run inside the pseudo terminal.
#[derive(Clone, Debug)]
pub struct ShellCommand {
    /// Program to execute.
    pub program: PathBuf,
    /// Arguments passed to the program.
    pub args: Vec<String>,
    /// Working directory; `None` inherits the current one.
    pub cwd: Option<PathBuf>,
}

impl ShellCommand {
    /// Creates a command for `program` with no arguments.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
        }
    }

    /// Appends one argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Sets the working directory of the child.
    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

/// Detects a usable default shell for the current platform.
///
/// Windows: PowerShell 7 (`pwsh`) → Windows PowerShell → `cmd.exe`.
/// Unix: `$SHELL` → `/bin/sh`.
pub fn default_shell() -> ShellCommand {
    #[cfg(windows)]
    {
        for candidate in ["pwsh.exe", "powershell.exe"] {
            if let Some(path) = find_in_path(candidate) {
                return ShellCommand::new(path).arg("-NoLogo");
            }
        }
        if let Some(comspec) = std::env::var_os("ComSpec") {
            return ShellCommand::new(comspec);
        }
        ShellCommand::new("cmd.exe")
    }

    #[cfg(unix)]
    {
        if let Some(shell) = std::env::var_os("SHELL") {
            return ShellCommand::new(shell);
        }
        ShellCommand::new("/bin/sh")
    }
}

/// Looks `name` up on `PATH`, returning the first existing match.
///
/// On Windows `name` is expected to carry its extension (`pwsh.exe`).
#[cfg(any(windows, test))]
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::find_in_path;

    #[test]
    fn finds_known_executable_on_path() {
        #[cfg(windows)]
        let name = "cmd.exe";
        #[cfg(unix)]
        let name = "sh";

        assert!(find_in_path(name).is_some(), "{name} should be on PATH");
        assert!(find_in_path("au-definitely-not-a-real-program").is_none());
    }
}
