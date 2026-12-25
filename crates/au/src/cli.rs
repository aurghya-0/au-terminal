//! Command-line parsing for the `au` binary.

use std::path::PathBuf;

/// Help text printed by `au --help`.
pub const USAGE: &str = "\
au — cross-platform terminal emulator

Usage: au [OPTIONS]

Options:
  --config <path>       Configuration file (default: platform config directory)
  --shell <program>     Shell executable (overrides config and auto-detection)
  --working-dir <path>  Working directory for the shell
  --log-level <level>   error | warn | info | debug | trace (default: warn)
  --trace               Log per-frame timings (implies --log-level trace)
  --allow-osc52         Allow OSC 52 clipboard reads/writes (sets policy to allow)
  -h, --help            Print this help
  -V, --version         Print version
";

/// Verbosity threshold for stderr logging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    /// Only errors.
    Error,
    /// Errors and warnings.
    Warn,
    /// Errors, warnings and informational messages.
    Info,
    /// Everything except per-event trace spam.
    Debug,
    /// Everything.
    Trace,
}

impl LogLevel {
    /// Parses a level name (`error`, `warn`/`warning`, `info`, `debug`,
    /// `trace`), case-insensitively.
    ///
    /// # Errors
    /// Returns a message naming the bad value when it is not a known level.
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" | "warning" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err(format!(
                "invalid log level `{text}` (expected error, warn, info, debug, or trace)"
            )),
        }
    }

    /// Numeric severity rank for filtering (higher enables more output).
    pub(crate) fn rank(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::Warn => 1,
            Self::Info => 2,
            Self::Debug => 3,
            Self::Trace => 4,
        }
    }
}

/// Parsed options for a normal launch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cli {
    /// Explicit `--config` path; `None` uses the platform default.
    pub config: Option<PathBuf>,
    /// `--shell` override.
    pub shell: Option<String>,
    /// `--working-dir` override.
    pub working_dir: Option<String>,
    /// `--log-level` override.
    pub log_level: Option<LogLevel>,
    /// `--trace` per-frame timing output.
    pub trace: bool,
    /// `--allow-osc52` sets the OSC 52 policy to `allow`.
    pub allow_osc52: bool,
}

/// What the process should do after parsing arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Run the terminal with these options.
    Run(Cli),
    /// Print [`USAGE`] and exit successfully.
    Help,
    /// Print the version and exit successfully.
    Version,
}

/// Parses command-line arguments (excluding argv[0]).
///
/// # Errors
/// Returns a user-facing message for unknown options, missing or empty
/// values, invalid log levels, and unexpected positional arguments.
pub fn parse<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    let mut cli = Cli::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--trace" => cli.trace = true,
            "--allow-osc52" => cli.allow_osc52 = true,
            "--config" | "--shell" | "--working-dir" | "--log-level" => {
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.starts_with('-'))
                    .ok_or_else(|| format!("missing value for `{arg}`"))?;
                assign(&mut cli, arg, value)?;
                index += 1;
            }
            _ => {
                if let Some((flag, value)) = arg.split_once('=') {
                    if matches!(
                        flag,
                        "--config" | "--shell" | "--working-dir" | "--log-level"
                    ) {
                        assign(&mut cli, flag, value)?;
                    } else if flag.starts_with('-') {
                        return Err(format!("unknown option `{flag}`"));
                    } else {
                        return Err(format!("unexpected argument `{arg}`"));
                    }
                } else if arg.starts_with('-') {
                    return Err(format!("unknown option `{arg}`"));
                } else {
                    return Err(format!("unexpected argument `{arg}`"));
                }
            }
        }
        index += 1;
    }
    Ok(Command::Run(cli))
}

fn assign(cli: &mut Cli, flag: &str, value: &str) -> Result<(), String> {
    match flag {
        "--config" => {
            let value = value.trim();
            if value.is_empty() {
                return Err("missing value for `--config`".to_owned());
            }
            cli.config = Some(PathBuf::from(value));
        }
        "--shell" => {
            let value = value.trim();
            if value.is_empty() {
                return Err("missing value for `--shell`".to_owned());
            }
            cli.shell = Some(value.to_owned());
        }
        "--working-dir" => {
            let value = value.trim();
            if value.is_empty() {
                return Err("missing value for `--working-dir`".to_owned());
            }
            cli.working_dir = Some(value.to_owned());
        }
        "--log-level" => cli.log_level = Some(LogLevel::parse(value)?),
        _ => unreachable!("only value flags are passed to assign"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command, LogLevel, parse};

    fn parse_args(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn no_arguments_runs_with_defaults() {
        assert_eq!(parse_args(&[]), Ok(Command::Run(Cli::default())));
    }

    #[test]
    fn parses_flags_with_spaces_and_equals() {
        let expected = Cli {
            config: Some("/tmp/au.toml".into()),
            shell: Some("/bin/zsh".to_owned()),
            working_dir: Some("/tmp".to_owned()),
            log_level: Some(LogLevel::Debug),
            trace: true,
            allow_osc52: true,
        };
        assert_eq!(
            parse_args(&[
                "--config",
                "/tmp/au.toml",
                "--shell=/bin/zsh",
                "--working-dir",
                "/tmp",
                "--log-level=DEBUG",
                "--trace",
                "--allow-osc52",
            ]),
            Ok(Command::Run(expected))
        );
    }

    #[test]
    fn repeated_value_flags_use_the_last_one() {
        let command = parse_args(&["--shell", "sh", "--shell", "zsh"]).unwrap();
        let Command::Run(cli) = command else {
            panic!("expected run");
        };
        assert_eq!(cli.shell.as_deref(), Some("zsh"));
    }

    #[test]
    fn help_and_version_short_circuit() {
        assert_eq!(parse_args(&["--help"]), Ok(Command::Help));
        assert_eq!(parse_args(&["-h"]), Ok(Command::Help));
        assert_eq!(parse_args(&["--version"]), Ok(Command::Version));
        assert_eq!(parse_args(&["-V"]), Ok(Command::Version));
    }

    #[test]
    fn rejects_bad_arguments_with_actionable_messages() {
        for (args, needle) in [
            (&["--bogus"][..], "unknown option `--bogus`"),
            (&["file.txt"][..], "unexpected argument `file.txt`"),
            (&["--config"][..], "missing value for `--config`"),
            (&["--shell", "--trace"][..], "missing value for `--shell`"),
            (&["--config="][..], "missing value for `--config`"),
            (&["--shell=   "][..], "missing value for `--shell`"),
            (&["--log-level=loud"][..], "invalid log level `loud`"),
        ] {
            let err = parse_args(args).unwrap_err();
            assert!(err.contains(needle), "args {args:?}: {err}");
        }
    }
}
