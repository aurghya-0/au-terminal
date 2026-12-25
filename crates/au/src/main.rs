//! `au` binary entry point.

mod cli;

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;

use cli::{Command, LogLevel, USAGE};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

fn main() -> anyhow::Result<()> {
    let cli = match cli::parse(std::env::args().skip(1)) {
        Ok(Command::Run(cli)) => cli,
        Ok(Command::Help) => {
            print!("{USAGE}");
            return Ok(());
        }
        Ok(Command::Version) => {
            println!("au {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Err(err) => {
            eprintln!("au: {err}");
            eprintln!("Try `au --help` for usage.");
            std::process::exit(2);
        }
    };

    let level = cli.log_level.unwrap_or(if cli.trace {
        LogLevel::Trace
    } else {
        LogLevel::Warn
    });
    tracing::subscriber::set_global_default(StderrSubscriber { level })
        .expect("no other tracing subscriber is installed");

    let config = match au_config::load(cli.config.as_deref()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("au: {err}");
            eprintln!("au: using default configuration");
            au_config::Config::default()
        }
    };
    let overrides = au_app::Overrides {
        shell: cli.shell,
        working_directory: cli.working_dir.map(PathBuf::from),
        allow_osc52: cli.allow_osc52,
    };

    au_app::run(au_app::Options {
        trace: cli.trace,
        config,
        config_path: cli.config,
        overrides,
    })?;
    Ok(())
}

/// Minimal stderr subscriber filtered by log level: prints the level, the
/// event's message and any fields on one line. Avoids pulling in
/// `tracing-subscriber` just for diagnostics.
struct StderrSubscriber {
    level: LogLevel,
}

fn level_rank(level: tracing::Level) -> u8 {
    match level {
        tracing::Level::ERROR => 0,
        tracing::Level::WARN => 1,
        tracing::Level::INFO => 2,
        tracing::Level::DEBUG => 3,
        tracing::Level::TRACE => 4,
    }
}

impl Subscriber for StderrSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        level_rank(*metadata.level()) <= self.level.rank()
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = LineVisitor(String::new());
        event.record(&mut visitor);
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "{} {}",
            event.metadata().level().as_str(),
            visitor.0
        );
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn clone_span(&self, id: &Id) -> Id {
        id.clone()
    }

    fn try_close(&self, _id: Id) -> bool {
        true
    }
}

/// Formats one event's fields: the message first, then `key=value` pairs.
struct LineVisitor(String);

impl Visit for LineVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, " {}={}", field.name(), value);
        }
    }
}
