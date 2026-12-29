//! One synchronous subscriber on the dispatch (or supervisor) thread. Workers keep their
//! existing pipes and deadlines. Only the private run file gets child arguments and stderr.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Output};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

use crate::runlog;

thread_local! {
    static TRACE: RefCell<Option<Timeline>> = const { RefCell::new(None) };
    static LEVEL: std::cell::Cell<LevelFilter> = const { std::cell::Cell::new(LevelFilter::OFF) };
}

/// Private to the detached process. Do not change BP_LOG for the programs it runs.
pub(crate) const SUPERVISOR_LEVEL: &str = "BRANCHPOD_SUPERVISOR_LOG_LEVEL";

pub(crate) fn level() -> LevelFilter {
    LEVEL.get()
}

pub(crate) fn install(
    verbose: bool,
    path: Option<&Path>,
    supervisor: bool,
) -> tracing::subscriber::DefaultGuard {
    let key = if supervisor {
        SUPERVISOR_LEVEL
    } else {
        "BP_LOG"
    };
    let filter = if verbose {
        LevelFilter::DEBUG
    } else {
        std::env::var(key)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(LevelFilter::OFF)
    };
    LEVEL.set(filter);
    if let Some(path) = path {
        match runlog::new_private(path, b"[\n") {
            Ok(file) => TRACE.set(Some(Timeline { file, first: true })),
            Err(e) => {
                let _ = writeln!(
                    io::stderr(),
                    "branchpod: cannot create trace {}: {e}",
                    path.display()
                );
            }
        }
    }
    tracing::subscriber::set_default(
        tracing_subscriber::registry().with(Diagnostics(Instant::now())),
    )
}

struct Timeline {
    file: File,
    first: bool,
}

impl Timeline {
    fn push(&mut self, value: Value) -> io::Result<()> {
        if !self.first {
            self.file.write_all(b",\n")?;
        }
        self.first = false;
        write!(self.file, "{value}")
    }
}

// Also called explicitly before process::exit for exec.
pub(crate) fn finish() {
    if let Some(mut trace) = TRACE.take()
        && let Err(e) = trace.file.write_all(b"\n]\n")
    {
        let _ = writeln!(io::stderr(), "branchpod: cannot finish trace: {e}");
    }
}

struct Diagnostics(Instant);

struct Timing {
    start: Instant,
    fields: Fields,
}

// Keep private fields separate from the moment they are visited, whether set when
// opening a span, recorded later, or attached to an event.
struct Fields {
    shared: Value,
    private: serde_json::Map<String, Value>,
}

impl Fields {
    fn new() -> Self {
        Self {
            shared: json!({}),
            private: serde_json::Map::new(),
        }
    }

    fn emit(&mut self, mut row: Value) {
        row.as_object_mut().unwrap().append(&mut self.private);
        runlog::diagnostic(row);
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "argv" => {
                self.private.insert(
                    "argv".into(),
                    serde_json::from_str(value).unwrap_or_default(),
                );
            }
            "stderr" => {
                self.private.insert("stderr".into(), Value::from(value));
            }
            key => self.shared[key] = Value::from(value),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

fn display(meta: &Metadata<'_>, fields: &Value, phase: &str) {
    if *meta.level() <= level() {
        let _ = writeln!(
            io::stderr(),
            "branchpod {} {} {phase} {fields}",
            meta.level(),
            meta.name()
        );
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Diagnostics {
    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, S>) -> bool {
        meta.target().starts_with("branchpod::")
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::new();
        attrs.record(&mut fields);
        let meta = attrs.metadata();
        display(meta, &fields.shared, "begin");
        fields.emit(json!({"span":meta.name(), "phase":"begin", "fields":fields.shared, "ts_ms":crate::ledger::now_ms()}));
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(Timing {
                start: Instant::now(),
                fields,
            });
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(timing) = span.extensions_mut().get_mut::<Timing>()
        {
            values.record(&mut timing.fields);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(Timing { start, mut fields }) = span.extensions_mut().remove::<Timing>() else {
            return;
        };
        let elapsed = start.elapsed();
        let meta = span.metadata();
        display(
            meta,
            &fields.shared,
            &format!("end ({} us)", elapsed.as_micros()),
        );
        TRACE.with_borrow_mut(|out| {
            if let Some(timeline) = out && let Err(e) = timeline.push(json!({
                "ph":"X", "pid":std::process::id(), "tid":1, "name":meta.name(),
                "ts":start.duration_since(self.0).as_micros(), "dur":elapsed.as_micros(), "args":fields.shared
            })) {
                *out = None;
                let _ = writeln!(io::stderr(), "branchpod: cannot write trace: {e}");
            }
        });
        fields.emit(json!({"span":meta.name(), "phase":"end", "elapsed_us":elapsed.as_micros(), "fields":fields.shared}));
    }

    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::new();
        event.record(&mut fields);
        display(event.metadata(), &fields.shared, "");
        fields.emit(json!({"event": fields.shared, "ts_ms": crate::ledger::now_ms()}));
    }
}

pub(crate) fn child(role: &str, argv: &[String]) -> tracing::span::EnteredSpan {
    tracing::info_span!(
        "child",
        role,
        argv = serde_json::to_string(argv).unwrap().as_str(),
        status = tracing::field::Empty,
        stderr = tracing::field::Empty
    )
    .entered()
}

pub(crate) fn command(role: &str, cmd: &Command) -> tracing::span::EnteredSpan {
    let argv: Vec<_> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    child(role, &argv)
}

pub(crate) fn result(span: &tracing::Span, status: ExitStatus, stderr: &[u8]) {
    span.record("status", tracing::field::display(status));
    span.record("stderr", String::from_utf8_lossy(stderr).as_ref());
}

pub(crate) fn git(cmd: &mut Command) -> io::Result<Output> {
    let span = command("git", cmd);
    let output = cmd.output()?;
    result(&span, output.status, &output.stderr);
    Ok(output)
}

/// Start draining before spawn. Descendants can outlive a timed query or readiness hook;
/// keep bounded memory and let the caller give up without joining the reader.
pub(crate) fn stderr_pipe() -> io::Result<(io::PipeWriter, StderrTail)> {
    let (reader, writer) = io::pipe()?;
    let (tx, ended) = mpsc::channel();
    let bytes = Arc::default();
    let tail = StderrTail {
        ended,
        bytes: Arc::clone(&bytes),
    };
    std::thread::Builder::new().spawn(move || {
        keep_tail(reader, &bytes);
        drop(tx);
    })?;
    Ok((writer, tail))
}

/// The end of what is written to a pipe.
pub(crate) struct StderrTail {
    /// Nothing is sent: it is closed after the last byte.
    ended: mpsc::Receiver<Infallible>,
    bytes: Arc<Mutex<VecDeque<u8>>>,
}

impl StderrTail {
    /// Waits for the end up to `limit`. A process that we do not reach may hold the pipe open: then it is
    /// what has arrived so far.
    pub(crate) fn wait(&self, limit: Duration) -> Vec<u8> {
        let _ = self.ended.recv_timeout(limit);
        let bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        bytes.iter().copied().collect()
    }
}

fn keep_tail(mut reader: io::PipeReader, bytes: &Mutex<VecDeque<u8>>) {
    const LIMIT: usize = 8192;
    let mut buf = [0; LIMIT];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut bytes = bytes.lock().unwrap_or_else(|e| e.into_inner());
                let len = bytes.len();
                bytes.drain(..(len + n).saturating_sub(LIMIT));
                bytes.extend(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_fields_stay_private_even_when_recorded_in_reverse_order() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("trace.json");
        let _subscriber = install(false, Some(&file), false);
        {
            let span = tracing::info_span!(
                "child",
                stderr = "private-stderr",
                argv = tracing::field::Empty,
                role = "test"
            )
            .entered();
            span.record("argv", r#"["private-argv"]"#);
        }
        finish();
        let trace = std::fs::read_to_string(file).unwrap();
        assert!(!trace.contains("private-"));
        let rows: Vec<Value> = serde_json::from_str(&trace).unwrap();
        assert_eq!(rows[0]["args"], json!({"role":"test"}));
    }
}
