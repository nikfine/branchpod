//! The tests of an integration play documents and events recorded from a real `branchpod`. Here this
//! build has to answer with every field that they have, so that a change of the contract cannot pass
//! unnoticed by the integration: record it anew, and correct what reads it.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const DOCUMENTS: &str = include_str!("../integrations/orca/fixtures/documents.json");
const EVENTS: &str = include_str!("../integrations/orca/fixtures/events.jsonl");
/// Its snapshot has pods.
const EVENTS_LATER: &str = include_str!("../integrations/orca/fixtures/events-while-busy.jsonl");

/// For all that comes until an event does. A heartbeat every few seconds is no reason to go on waiting.
const LONGEST: Duration = Duration::from_secs(30);

/// Their value decides what a reader does, so it is part of the contract, too.
const WORDS: [&str; 10] = [
    "code",
    "event",
    "kind",
    "limit",
    "outcome",
    "reason",
    "state",
    "status",
    "type",
    "unfinished",
];

/// The fields of a document, `resources[service].runtime.state=running`. Items of a list are told
/// apart by their kind, and names that the configuration or the worktree gives are left out.
fn shape(value: &Value, path: &str, into: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                let named = [".ports", ".usage.pods", ".admission.pods"]
                    .iter()
                    .any(|names| path.ends_with(names));
                let key = if named { "*" } else { key };
                let path = format!("{path}.{key}");
                match value {
                    Value::String(word) if WORDS.contains(&key) => {
                        into.insert(format!("{path}={word}"));
                    }
                    value => shape(value, &path, into),
                }
            }
        }
        Value::Array(items) => {
            into.insert(format!("{path}: list"));
            for item in items {
                let kind = item["kind"].as_str().unwrap_or("");
                shape(item, &format!("{path}[{kind}]"), into);
            }
        }
        value => {
            let kind = match value {
                Value::String(_) => "text",
                Value::Number(_) => "number",
                Value::Bool(_) => "flag",
                _ => "null",
            };
            into.insert(format!("{path}: {kind}"));
        }
    }
}

fn assert_has_fields_of(recorded: &Value, actual: &Value, what: &str) {
    let of = |value| {
        let mut fields = BTreeSet::new();
        shape(value, "", &mut fields);
        fields
    };
    let actual_fields = of(actual);
    let missing: Vec<_> = of(recorded)
        .into_iter()
        .filter(|field| !actual_fields.contains(field))
        .collect();
    assert!(
        missing.is_empty(),
        "{what}: integrations/orca/fixtures has fields that this build does not give. Record them \
         anew and look at integrations/orca/src/contract.ts: {missing:#?}\n{actual:#}"
    );
}

/// The configuration that the documents were recorded with, for the shells of all systems.
fn config() -> String {
    let script = |windows: &str, unix: &str| {
        if cfg!(windows) {
            json!(["cmd", "/d", "/c", windows])
        } else {
            json!(["sh", "-c", unix])
        }
    };
    format!(
        r#"version = 1
port.web.range = [42000, 42499]
port.api.range = [42500, 42999]
file = [{{ path = ".env", mode = "copy", optional = true }}]

[[command]]
name = "app"
create = {create}
destroy = {destroy}

[[service]]
name = "web"
run = {web}

[[service]]
name = "worker"
run = {worker}
"#,
        create = script(
            "if exist broken (exit 7) else echo 0123456789ab",
            "[ ! -e broken ] || exit 7; echo 0123456789ab"
        ),
        destroy = script("exit 0", "true"),
        web = script("ping -n 300 127.0.0.1 > nul", "exec sleep 300"),
        worker = script(
            "echo working& for /L %i in (1,1,300) do @(if exist go (exit 3) else ping -n 2 127.0.0.1 > nul)",
            "echo working; until [ -e go ]; do sleep 0.1; done; exit 3"
        ),
    )
}

struct Setup {
    _tmp: tempfile::TempDir,
    base: PathBuf,
}

/// So that no service stays behind if the test fails.
impl Drop for Setup {
    fn drop(&mut self) {
        for name in ["feature-x", "broken"] {
            let _ = self.json("down", name);
        }
    }
}

impl Setup {
    fn new() -> Setup {
        common::enter_harmless_job();
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let setup = Setup { _tmp: tmp, base };
        let main = setup.path("main");
        fs::create_dir(&main).unwrap();
        fs::write(main.join("branchpod.toml"), config()).unwrap();
        fs::write(main.join(".gitignore"), ".env\ngo\nbroken\n").unwrap();
        setup.git(&["init", "-q"]);
        setup.git(&["add", "."]);
        let who = ["-c", "user.name=a", "-c", "user.email=a@example.org"];
        setup.git(&[&who[..], &["commit", "-qm", "init"]].concat());
        fs::write(main.join(".env"), "SECRET=1\n").unwrap();
        // Only this pod and one more.
        fs::write(
            main.join("branchpod.local.toml"),
            "version = 1\nmax_pods = 2\n",
        )
        .unwrap();
        for name in ["feature-x", "broken", "fix"] {
            let path = setup.path(name);
            setup.git(&["worktree", "add", "-q", path.to_str().unwrap()]);
        }
        fs::write(setup.path("broken").join("broken"), "").unwrap();
        setup
    }

    fn path(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    fn git(&self, args: &[&str]) {
        let main = self.path("main");
        let status = Command::new("git").arg("-C").arg(main).args(args).status();
        assert!(status.unwrap().success(), "{args:?}");
    }

    fn command(&self) -> Command {
        let mut bp = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        bp.env("BRANCHPOD_HOME", self.path("home"))
            .env_remove("BP_MAX_PODS")
            .env_remove("BP_MIN_FREE_MEMORY");
        bp
    }

    /// Output to a file: a supervisor that held a pipe would keep us waiting.
    fn answer(&self, args: &[&str], path: Option<&Path>) -> Value {
        let stdout = self.path("stdout");
        let status = self
            .command()
            .args(args)
            .arg("--json")
            .args(path)
            .stdout(fs::File::create(&stdout).unwrap())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let text = fs::read_to_string(stdout).unwrap();
        let document: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {status} {text}"));
        json!({ "code": status.code(), "document": document })
    }

    fn json(&self, command: &str, name: &str) -> Value {
        self.answer(&[command], Some(&self.path(name)))
    }
}

struct Watcher {
    child: Child,
    lines: Receiver<String>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Watcher {
    fn new(setup: &Setup) -> Watcher {
        let mut child = setup
            .command()
            .args(["events", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, lines) = channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Watcher { child, lines }
    }

    /// `None` if nothing comes until then, or never will.
    fn next(&self, end: Instant) -> Option<Value> {
        let left = end.saturating_duration_since(Instant::now());
        let line = self.lines.recv_timeout(left).ok()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    fn snapshot(&self) -> Value {
        self.next(Instant::now() + LONGEST).expect("no snapshot")
    }
}

#[test]
fn this_build_answers_as_the_recorded_one() {
    let recorded: Value = serde_json::from_str(DOCUMENTS).unwrap();
    let same = |name: &str, actual: &Value| {
        assert!(recorded[name].is_object(), "{name} is not recorded");
        assert_has_fields_of(&recorded[name], actual, name);
        assert_eq!(recorded[name]["code"], actual["code"], "{name}");
    };
    let s = Setup::new();

    let watcher = Watcher::new(&s);
    let mut told = vec![watcher.snapshot()];

    same("ls-empty", &s.answer(&["ls"], None));
    same("status-no-pod", &s.json("status", "feature-x"));
    same("usage-free", &s.json("usage", "feature-x"));
    same("up-created", &s.json("up", "feature-x"));
    same("status-healthy", &s.json("status", "feature-x"));
    same("up-already", &s.json("up", "feature-x"));
    same("up-incomplete", &s.json("up", "broken"));
    same("up-down-first", &s.json("up", "broken"));
    same("status-unfinished", &s.json("status", "broken"));
    same("ls-unfinished", &s.answer(&["ls"], None));
    same("usage-full", &s.json("usage", "fix"));
    same("up-limit", &s.json("up", "fix"));

    same("up-main-checkout", &s.json("up", "main"));
    for name in ["nothing", "plain", "invalid"] {
        fs::create_dir(s.path(name)).unwrap();
    }
    same("usage-not-a-worktree", &s.json("usage", "nothing"));
    s.git(&["init", "-q", "../plain"]);
    same("usage-no-config", &s.json("usage", "plain"));
    s.git(&["init", "-q", "../invalid"]);
    let config = s.path("invalid").join("branchpod.toml");
    fs::write(config, "version = 1\nnonsense = 1\n").unwrap();
    same("usage-config-invalid", &s.json("usage", "invalid"));

    // Until all have been told: what comes and goes between two looks is not.
    let mut wait_for = |event: &str, state: Option<&str>| {
        let end = Instant::now() + LONGEST;
        while !told.iter().any(|e| {
            e["event"] == event && state.is_none_or(|state| e["service"]["state"] == state)
        }) {
            let Some(next) = watcher.next(end) else {
                let told: Vec<_> = told.iter().map(|e| e["event"].to_string()).collect();
                panic!(
                    "this build did not tell {event} ({}) within {LONGEST:?}, only {}",
                    state.unwrap_or("any state"),
                    told.join(", ")
                );
            };
            told.push(next);
        }
    };
    wait_for("service.started", None);
    wait_for("pod.up", None);
    wait_for("pod.failed", None);
    let recorded_later: Value = serde_json::from_str(EVENTS_LATER.lines().next().unwrap()).unwrap();
    let later = Watcher::new(&s).snapshot();
    let mut pods = later["pods"].as_array().unwrap().iter();
    let healthy = pods.find(|pod| pod["state"] == "up").unwrap();
    assert_has_fields_of(&recorded_later["pods"][0], healthy, "a pod of the snapshot");
    fs::write(s.path("feature-x").join("go"), "").unwrap();
    wait_for("service.exited", Some("exited"));
    same("status-degraded", &s.json("status", "feature-x"));

    same("down-clean", &s.json("down", "feature-x"));
    same("down-no-pod", &s.json("down", "feature-x"));
    wait_for("service.exited", Some("stopped"));
    wait_for("pod.down", None);

    let recorded: Vec<Value> = EVENTS
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for actual in &told {
        let of_the_same_kind = recorded.iter().find(|e| {
            e["event"] == actual["event"] && e["service"]["state"] == actual["service"]["state"]
        });
        let one = of_the_same_kind.unwrap_or_else(|| panic!("not recorded: {actual:#}"));
        assert_has_fields_of(one, actual, &actual["event"].to_string());
    }
}

#[test]
fn a_field_that_is_missing_or_another_is_noticed() {
    let of = |value: Value| {
        let mut fields = BTreeSet::new();
        shape(&value, "", &mut fields);
        fields
    };
    let one = of(json!({"pods": [{"id": "a", "ports": {"web": 1}, "state": "up"}]}));
    assert_eq!(
        one,
        of(json!({"pods": [{"id": "b", "ports": {"api": 2}, "state": "up"}]}))
    );
    for other in [
        json!({"pods": [{"id": "a", "ports": {"web": 1}, "state": "down"}]}),
        json!({"pods": [{"id": 1, "ports": {"web": 1}, "state": "up"}]}),
        json!({"pods": [{"id": "a", "ports": {"web": "1"}, "state": "up"}]}),
        json!({"pods": [{"ports": {"web": 1}, "state": "up"}]}),
    ] {
        assert!(!one.is_subset(&of(other)));
    }
}
