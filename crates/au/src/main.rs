//! `au` binary entry point.

use std::fmt::Write as _;
use std::io::Write as _;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

fn main() -> anyhow::Result<()> {
    let mut trace = false;
    let mut allow_osc52 = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--trace" => trace = true,
            "--allow-osc52" => allow_osc52 = true,
            _ => {}
        }
    }
    if trace {
        tracing::subscriber::set_global_default(TraceSubscriber)
            .expect("no other tracing subscriber is installed");
    }
    au_app::run(au_app::Options { trace, allow_osc52 })?;
    Ok(())
}

/// Minimal stderr subscriber for `--trace` mode: prints each event's message
/// and fields on one line. Avoids pulling in `tracing-subscriber` just for
/// frame-timing diagnostics.
struct TraceSubscriber;

impl Subscriber for TraceSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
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
        let _ = writeln!(stderr, "{}", visitor.0);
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
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}
