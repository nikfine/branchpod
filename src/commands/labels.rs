//! Opt-in command recovery for missing worktrees. Only the recorded argv run; the provider
//! must report actual labels and accept immutable, exact ids (including already absent ones).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize};

use super::{
    CommandSpec, OutputMode, Record, Vars, render_destroy, resolve_program, stdout_var, vars,
};

message_error!(NeedsGc);

const MAX_BYTES: usize = 64 * 1024;
const MAX_IDS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    pod: String,
    attempt: String,
    /// A recorded exit code, not just an error waiting for the program or a signal.
    pub(super) exited: bool,
    query: Vec<String>,
    destroy: Vec<String>,
    slot: usize,
    pending: Pending,
}

/// Absence means an old or non-participating command. Explicit null is not absence.
pub(super) fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Plan>, D::Error> {
    Plan::deserialize(d).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Pending {
    /// No gc yet. Include the id of a successful create even if the query misses it.
    Initial,
    /// Once checkpointed, never put that id back just because it is in stdout.
    Remaining(Vec<String>),
}

fn check_id(id: &str) -> Result<()> {
    ensure!(
        id.len() <= 128
            && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "invalid resource id for command gc"
    );
    Ok(())
}

pub(super) fn check_create(bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes).context("command gc requires a UTF-8 create id")?;
    check_id(
        text.strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text),
    )
}

const ATTEMPT: &str = "gc.attempt";

fn attempt_arg(argv: &[String], attempt: &str) -> bool {
    argv.iter().skip(1).any(|arg| arg.contains(attempt))
}

impl Plan {
    pub(super) fn new(
        spec: &CommandSpec,
        query: &[String],
        vars: &Vars,
    ) -> Result<(Vec<String>, Self)> {
        ensure!(
            spec.output == OutputMode::Stdout,
            "gc requires output = stdout"
        );
        let argv = spec.destroy.as_ref().context("gc requires destroy")?;
        let own = stdout_var(&spec.name);
        let token = format!("{{{{{own}}}}}");
        let mut refs = argv
            .iter()
            .enumerate()
            .filter(|(_, arg)| vars::references(arg, &own));
        let (slot, arg) = refs
            .next()
            .context("gc requires destroy to reference its own stdout")?;
        ensure!(
            slot > 0 && vars::plain_reference(arg, &own, true) && refs.next().is_none(),
            "gc requires its own stdout as one separate destroy argument"
        );
        for argv in [spec.create.as_slice(), query] {
            ensure!(
                argv.iter()
                    .skip(1)
                    .any(|arg| vars::plain_reference(arg, ATTEMPT, false))
                    && !vars::references(&argv[0], ATTEMPT),
                "gc requires an unfiltered gc.attempt argument in both create and gc"
            );
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|e| anyhow::anyhow!("cannot generate gc attempt: {e}"))?;
        let attempt = format!("{:032x}", u128::from_be_bytes(bytes));
        let mut local = vars.clone();
        local.set(ATTEMPT, attempt.as_str());
        let create = local.render_all(&spec.create).context("create")?;
        let query = local.render_all(query).context("gc")?;
        let mut probe = vars.clone();
        probe.set(own, token);
        let plan = Self {
            pod: vars.get("pod.id").context("missing pod id")?.to_owned(),
            attempt,
            exited: false,
            query,
            destroy: render_destroy(&probe, argv)?,
            slot,
            pending: Pending::Initial,
        };
        plan.check_argv(&spec.name)?;
        Ok((create, plan))
    }

    fn check_argv(&self, name: &str) -> Result<()> {
        crate::config::check_name("command", name)?;
        for argv in [&self.query, &self.destroy] {
            ensure!(
                argv.first().is_some_and(|p| !p.trim().is_empty())
                    && argv.iter().all(|a| !a.contains(['\r', '\n', '\0'])),
                "invalid command gc argv"
            );
        }
        let token = format!("{{{{{}}}}}", stdout_var(name));
        ensure!(
            self.slot > 0
                && self.destroy.get(self.slot) == Some(&token)
                && self.destroy.iter().filter(|a| **a == token).count() == 1,
            "invalid command gc destroy slot"
        );
        Ok(())
    }

    fn argv(&self, id: &str) -> Vec<String> {
        let mut argv = self.destroy.clone();
        argv[self.slot] = id.to_owned();
        argv
    }

    pub(crate) fn validate(&self, record: &Record, pod: &str, name: &str) -> Result<()> {
        ensure!(self.pod == pod, "command gc plan belongs to another pod");
        self.check_argv(name)?;
        ensure!(
            self.attempt.len() == 32
                && self
                    .attempt
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && attempt_arg(&record.create, &self.attempt)
                && attempt_arg(&self.query, &self.attempt),
            "invalid command gc attempt"
        );
        ensure!(
            !record.create_failed || (!self.exited && matches!(self.pending, Pending::Initial)),
            "inconsistent unstarted command gc plan"
        );
        ensure!(
            record.file.is_none(),
            "unexpected file in command gc record"
        );
        if let Some(id) = &record.stdout {
            check_id(id)?;
            ensure!(
                self.exited
                    && !record.create_failed
                    && record.destroy_unresolved.is_none()
                    && record.destroy.as_ref() == Some(&self.argv(id)),
                "inconsistent command gc destroy"
            );
        } else {
            ensure!(
                record.destroy.is_none()
                    && record
                        .destroy_unresolved
                        .as_ref()
                        .is_some_and(|args| args.len() == self.destroy.len()
                            && vars::plain_reference(&args[self.slot], &stdout_var(name), true)),
                "invalid command gc intent"
            );
        }
        if let Pending::Remaining(ids) = &self.pending {
            ensure!(
                ids.len() <= MAX_IDS && ids.windows(2).all(|pair| pair[0] < pair[1]),
                "invalid pending command gc ids"
            );
            for id in ids {
                check_id(id)?;
            }
        }
        Ok(())
    }

    pub(crate) fn needs_gc(&self, record: &Record) -> bool {
        !matches!(self.pending, Pending::Initial)
            || (record.stdout.is_none() && !record.create_failed)
    }
}

fn parse(
    bytes: &[u8],
    pod: &str,
    name: &str,
    attempt: &str,
    exited: bool,
) -> Result<BTreeSet<String>> {
    let text = std::str::from_utf8(bytes).context("gc query output is not UTF-8")?;
    let mut ids = BTreeSet::new();
    let mut confirmed = false;
    for line in text.lines() {
        ensure!(!confirmed, "gc completion must be the last row");
        let mut fields = line.split('\t');
        ensure!(
            fields.next() == Some(pod)
                && fields.next() == Some(name)
                && fields.next() == Some(attempt),
            "gc query label mismatch"
        );
        let id = fields.next().context("gc query missing id")?;
        // The extra field keeps an id (even a literal "!complete") from posing as proof.
        if id.is_empty() && fields.next() == Some("!complete") && fields.next().is_none() {
            confirmed = true;
            continue;
        }
        check_id(id)?;
        ensure!(
            fields.next().is_none() && ids.insert(id.to_owned()),
            "extra field or duplicate gc id"
        );
        ensure!(ids.len() <= MAX_IDS, "too many gc results");
    }
    ensure!(
        exited || confirmed,
        "create completion unknown; verify this attempt with the provider and have the query confirm completion before retrying gc"
    );
    Ok(ids)
}

pub(crate) fn collect(
    record: &mut Record,
    pod: &str,
    name: &str,
    cwd: &Path,
    mut save: impl FnMut(serde_json::Value) -> Result<()>,
) -> Result<bool> {
    let mut ids = BTreeSet::new();
    match &record.gc.as_ref().unwrap().pending {
        Pending::Initial => {
            ids.extend(record.stdout.iter().cloned());
            // Even a failed query must not let a subsequent down forget the recovery plan.
            checkpoint(record, &ids, &mut save)?;
        }
        Pending::Remaining(remaining) => ids.extend(remaining.iter().cloned()),
    }
    let plan = record.gc.as_ref().unwrap();
    let bytes = query(&plan.query, cwd, Duration::from_secs(30))?;
    let before = ids.len();
    ids.extend(parse(&bytes, pod, name, &plan.attempt, plan.exited)?);
    ensure!(ids.len() <= MAX_IDS, "too many pending gc ids");
    if ids.len() != before {
        checkpoint(record, &ids, &mut save)?;
    }
    let ran = !ids.is_empty();
    // If a destroy succeeded but was not recorded, its retry must tolerate an absent id.
    while let Some(id) = ids.pop_first() {
        let argv = record.gc.as_ref().unwrap().argv(&id);
        let span = crate::diagnostics::child("gc destroy", &argv);
        let (mut cmd, errors) = command(&argv, cwd);
        let status = cmd
            .stdout(Stdio::null())
            .status()
            .context("cannot run gc destroy")?;
        drop(cmd);
        span.record("status", tracing::field::display(status));
        record_errors(&span, errors, Duration::from_millis(50));
        ensure!(status.success(), "gc destroy failed: {status}");
        checkpoint(record, &ids, &mut save)?;
    }
    Ok(ran)
}

fn checkpoint(
    record: &mut Record,
    ids: &BTreeSet<String>,
    save: &mut impl FnMut(serde_json::Value) -> Result<()>,
) -> Result<()> {
    record.gc.as_mut().unwrap().pending = Pending::Remaining(ids.iter().cloned().collect());
    save(serde_json::to_value(record)?)
}

type Errors = Option<crate::diagnostics::StderrTail>;

fn command(argv: &[String], cwd: &Path) -> (Command, Errors) {
    let mut cmd = Command::new(resolve_program(&argv[0], cwd, &BTreeMap::new()));
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let errors = crate::diagnostics::stderr_pipe()
        .ok()
        .map(|(writer, tail)| {
            cmd.stderr(writer);
            tail
        });
    (cmd, errors)
}

// A pipe inherited by a descendant is not part of the query protocol. Never let it
// extend the query deadline or turn a successful destroy into a failure.
fn record_errors(span: &tracing::Span, errors: Errors, remaining: Duration) {
    if let Some(tail) = errors {
        let bytes = tail.wait(remaining.min(Duration::from_millis(50)));
        span.record("stderr", String::from_utf8_lossy(&bytes).as_ref());
    }
}

/// Wait for both EOF and successful exit. A descendant can inherit the pipe after the
/// program exits: never join a blocked reader on timeout. No query output goes to errors.
fn query(argv: &[String], cwd: &Path, timeout: Duration) -> Result<Vec<u8>> {
    let span = crate::diagnostics::child("gc query", argv);
    let (mut cmd, errors) = command(argv, cwd);
    let mut child = cmd
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot start gc query")?;
    drop(cmd);
    let stdout = child.stdout.take().unwrap();
    let start = Instant::now();
    let result = (|| {
        let reader = std::thread::Builder::new().spawn(move || {
            let mut buf = Vec::new();
            stdout.take(MAX_BYTES as u64 + 1).read_to_end(&mut buf)?;
            ensure!(buf.len() <= MAX_BYTES, "gc query output exceeds 64 KiB");
            Ok(buf)
        })?;
        let pause = || -> Result<()> {
            ensure!(start.elapsed() < timeout, "gc query timed out");
            std::thread::sleep(Duration::from_millis(10));
            Ok(())
        };
        // Check the reader first: closing an overflowing pipe can also cause SIGPIPE.
        while !reader.is_finished() {
            pause()?;
        }
        let bytes = reader
            .join()
            .map_err(|_| anyhow::anyhow!("gc query reader failed"))??;
        loop {
            if let Some(status) = child.try_wait()? {
                span.record("status", tracing::field::display(status));
                ensure!(status.success(), "gc query failed: {status}");
                return Ok(bytes);
            }
            pause()?;
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    record_errors(&span, errors, timeout.saturating_sub(start.elapsed()));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_rows_and_ids() {
        assert!(parse(b"", "p", "app", "t", true).unwrap().is_empty());
        assert!(parse(b"", "p", "app", "t", false).is_err());
        assert!(
            parse(b"p\tapp\tt\t\t!complete\n", "p", "app", "t", false)
                .unwrap()
                .is_empty()
        );
        assert!(parse(b"p\tapp\tother\t\t!complete\n", "p", "app", "t", false).is_err());
        assert_eq!(
            parse(b"p\tapp\tt\ta-1\r\np\tapp\tt\tb.2_3", "p", "app", "t", true)
                .unwrap()
                .len(),
            2
        );
        for bytes in [
            b"\n".as_slice(),
            b"p\tapp\tt\ta\np\tapp\tt\ta",
            b"p\tapp\tt\ta\textra",
            b"p\tapp\tt\ta\n\n",
            b"p\tapp\tt\ta\r",
            b"p\tapp\tt\t\xff",
            b"p\tapp\tt\t--all",
            b"p\tapp\tt\ta b",
            b"p\tapp\tt\t.",
            b"p\tapp\tt\t!complete",
            b"p\tapp\tt\t\t!complete\np\tapp\tt\ta",
            b"p\tapp\tt\t\t!complete\textra",
            b"p\tapp\tt\t",
        ] {
            assert!(parse(bytes, "p", "app", "t", true).is_err(), "{bytes:?}");
        }
        let rows: String = (0..=MAX_IDS)
            .map(|id| format!("p\tapp\tt\t{id}\n"))
            .collect();
        assert!(parse(rows.as_bytes(), "p", "app", "t", true).is_err());
        assert!(check_create(b"id\r\n").is_ok());
        assert!(check_create(b"id\n\n").is_err());
        assert!(check_create(&[b'a'; 129]).is_err());
    }

    #[test]
    fn plan_requires_one_plain_id_slot_and_resolves_query_at_up() {
        let mut vars = Vars::default();
        vars.set("pod.id", "p");
        let spec: CommandSpec = serde_json::from_value(json!({
            "name":"app", "create":["create", "bp.attempt={{ gc.attempt }}"], "destroy":["remove", "{{ command.app.stdout }}"],
            "gc":["list", "{{pod.id}}", "{{gc.attempt}}"]
        }))
        .unwrap();
        let query = spec.gc.as_ref().unwrap();
        let (create, plan) = Plan::new(&spec, query, &vars).unwrap();
        assert_eq!(plan.query[1], "p");
        assert_eq!(plan.query[2], plan.attempt);
        assert_eq!(create[1], format!("bp.attempt={}", plan.attempt));
        assert_eq!(plan.destroy[1], "{{command.app.stdout}}");
        assert_ne!(
            plan.attempt,
            Plan::new(&spec, query, &vars).unwrap().1.attempt
        );
        for arg in ["fixed", "{{{{gc.attempt}}", "{{gc.attempt|slash}}"] {
            let mut bad = spec.clone();
            bad.create[1] = arg.into();
            assert!(Plan::new(&bad, query, &vars).is_err());
            assert!(Plan::new(&spec, &["query".into(), arg.into()], &vars).is_err());
        }
        assert!(Plan::new(&spec, &["{{command.app.stdout}}".into()], &vars).is_err());
        let token = "{{command.app.stdout}}";
        for args in [
            vec![token],
            vec!["remove", "fixed"],
            vec!["remove", "{{command.app.stdout|slash}}"],
            vec!["remove", token, token],
            vec!["remove", "prefix-{{command.app.stdout}}"],
        ] {
            let mut bad = spec.clone();
            bad.destroy = Some(args.into_iter().map(String::from).collect());
            assert!(Plan::new(&bad, query, &vars).is_err());
        }
    }

    #[test]
    fn damaged_plans_are_not_executable() {
        let attempt = "a".repeat(32);
        let original = json!({"create":["create", attempt], "stdout":"known", "destroy":["remove","known"],
            "gc":{"pod":"p", "attempt":attempt, "exited":true, "query":["list",attempt], "destroy":["remove","{{command.app.stdout}}"], "slot":1,
                "pending":{"remaining":["safe"]}}});
        let validate = |doc| -> Result<()> {
            let record: Record = serde_json::from_value(doc)?;
            record.gc.as_ref().unwrap().validate(&record, "p", "app")
        };
        validate(original.clone()).unwrap();
        for (path, bad) in [
            ("/gc", json!(null)),
            ("/gc/pod", json!("other")),
            ("/gc/attempt", json!("b".repeat(32))),
            ("/gc/exited", json!(false)),
            ("/gc/slot", json!(0)),
            ("/gc/slot", json!(5)),
            ("/gc/query", json!([])),
            ("/gc/destroy/1", json!("bad")),
            ("/destroy/1", json!("other")),
            ("/stdout", json!("-bad")),
            ("/gc/pending", json!(null)),
            ("/gc/pending/remaining", json!(["-bad"])),
            ("/gc/pending/remaining", json!(["a", "a"])),
        ] {
            let mut doc = original.clone();
            *doc.pointer_mut(path).unwrap() = bad;
            assert!(validate(doc).is_err(), "{path}");
        }
        let mut doc = original;
        doc["gc"].as_object_mut().unwrap().remove("pending");
        assert!(validate(doc).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn query_limits_include_eof_after_the_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        for (script, expected, seconds) in [
            ("sleep 3 & exit 0", "timed out", 1),
            ("while :; do printf 'private'; done", "exceeds", 5),
            ("echo private >&2; exit 1", "failed", 5),
        ] {
            let argv = ["sh".into(), "-c".into(), script.into()];
            let err = query(&argv, dir.path(), Duration::from_secs(seconds)).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(expected) && !msg.contains("private"), "{msg}");
        }
    }
}
