//! `bp events` as an integration reads it, while pods come and go.

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const PATIENCE: Duration = Duration::from_secs(30);

struct Home {
    _tmp: tempfile::TempDir,
    base: PathBuf,
}

/// Tears the pods down even if the test fails, so that no service stays behind.
impl Drop for Home {
    fn drop(&mut self) {
        for entry in fs::read_dir(&self.base).unwrap().flatten() {
            if entry.path().join("branchpod.toml").exists() {
                let _ = self.bp(&["down", entry.path().to_str().unwrap()]);
            }
        }
    }
}

impl Home {
    fn new() -> Home {
        common::enter_harmless_job();
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        Home { base, _tmp: tmp }
    }

    fn worktree(&self, name: &str, config: &str) -> PathBuf {
        let worktree = self.base.join(name);
        fs::create_dir(&worktree).unwrap();
        let git = Command::new("git")
            .arg("-C")
            .arg(&worktree)
            .args(["init", "-q"])
            .status();
        assert!(git.unwrap().success());
        let config = format!("version = 1\n{config}");
        fs::write(worktree.join("branchpod.toml"), config).unwrap();
        worktree
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut bp = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        bp.args(args).env("BRANCHPOD_HOME", self.base.join("home"));
        bp
    }

    /// Its output goes to files: a supervisor that held a pipe would keep us waiting.
    fn bp(&self, args: &[&str]) -> Output {
        let log = |name: &str| self.base.join(name);
        let (stdout, stderr) = (log("stdout"), log("stderr"));
        let status = self
            .command(args)
            .stdout(fs::File::create(&stdout).unwrap())
            .stderr(fs::File::create(&stderr).unwrap())
            .status()
            .unwrap();
        Output {
            status,
            stdout: fs::read(stdout).unwrap(),
            stderr: fs::read(stderr).unwrap(),
        }
    }

    fn run(&self, command: &str, worktree: &Path, code: i32) {
        let out = self.bp(&[command, worktree.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(code), "{out:?}");
    }

    /// The supervisor as `bp status` has it.
    fn supervisor(&self, worktree: &Path) -> Value {
        let out = self.bp(&["status", "--json", worktree.to_str().unwrap()]);
        let status: Value = serde_json::from_slice(&out.stdout).unwrap();
        let resources = status["resources"].as_array().unwrap();
        let supervisor = resources.iter().find(|r| r["kind"] == "supervisor");
        json!({ "state": "running", "process": supervisor.unwrap()["data"]["process"] })
    }

    fn watch(&self) -> Watcher {
        self.watch_from(&self.base)
    }

    fn watch_from(&self, dir: &Path) -> Watcher {
        let mut child = self
            .command(&["events", "--json"])
            .current_dir(dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, lines) = channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Watcher { child, lines }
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
    /// The next line that is no heartbeat.
    fn next(&self) -> Value {
        loop {
            let line = self.lines.recv_timeout(PATIENCE).unwrap();
            let event: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["schema"], 1);
            assert!(event["ts_ms"].as_u64().unwrap() > 1_700_000_000_000);
            if event["event"] != "heartbeat" {
                return event;
            }
        }
    }

    /// The next line, which must be this event of the pod in `worktree`.
    fn expect(&self, event: &str, worktree: &Path) -> Value {
        let next = self.next();
        assert_eq!(next["event"], event, "{next:#}");
        assert_eq!(next["pod"]["worktree"], json!(worktree), "{next:#}");
        next
    }
}

/// The service `web`, from a script for each shell.
fn service(windows: &str, unix: &str) -> String {
    let run = if cfg!(windows) {
        vec!["cmd", "/d", "/c", windows]
    } else {
        vec!["sh", "-c", unix]
    };
    format!("[[service]]\nname = \"web\"\nrun = {}\n", json!(run))
}

/// Writes nothing.
fn quiet() -> String {
    service("ping -n 300 127.0.0.1 > nul", "exec sleep 300")
}

/// Runs until there is a file `go` in the worktree, and exits with 3.
fn until_go() -> String {
    service(
        "for /L %i in (1,1,300) do @(if exist go (exit 3) else ping -n 2 127.0.0.1 > nul)",
        "until [ -e go ]; do sleep 0.1; done; exit 3",
    )
}

fn kill(process: &Value) {
    let pid = process["pid"].as_u64().unwrap().to_string();
    let out = if cfg!(windows) {
        // With its children, which would keep the directory in use.
        Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid])
            .output()
    } else {
        Command::new("kill").args(["-KILL", &pid]).output()
    };
    assert!(out.unwrap().status.success());
}

#[test]
fn a_pod_from_up_to_down() {
    let home = Home::new();
    let worktree = home.worktree("wt-\u{e9}", &until_go());
    let watcher = home.watch();
    let first = watcher.next();
    assert_eq!(first["event"], "snapshot");
    assert_eq!(first["pods"], json!([]));

    home.run("up", &worktree, 0);
    let started = watcher.expect("service.started", &worktree);
    assert_eq!(started["service"]["name"], "web");
    assert_eq!(started["service"]["state"], "running");
    let up = watcher.expect("pod.up", &worktree);
    assert_eq!(up["pod"], started["pod"]);

    // Who comes later finds it in the snapshot.
    let second = home.watch();
    assert_eq!(
        second.next()["pods"],
        json!([{
            "pod": up["pod"],
            "state": "up",
            "supervisor": home.supervisor(&worktree),
            "services": [started["service"]],
        }])
    );

    fs::write(worktree.join("go"), "").unwrap();
    for watcher in [&watcher, &second] {
        let service = &watcher.expect("service.exited", &worktree)["service"];
        assert_eq!(service["state"], "exited");
        assert_eq!(service["exit"], json!({ "code": 3 }));
        assert_eq!(service["process"], started["service"]["process"]);
        assert!(service["exited_at_ms"].as_u64().unwrap() > 1_700_000_000_000);
    }

    // Again: only what does not run is started.
    fs::remove_file(worktree.join("go")).unwrap();
    home.run("up", &worktree, 0);
    let again = watcher.expect("service.started", &worktree);
    assert_ne!(again["service"]["process"], started["service"]["process"]);

    home.run("down", &worktree, 0);
    let stopped = watcher.expect("service.exited", &worktree);
    assert_eq!(stopped["service"]["state"], "stopped");
    assert_eq!(watcher.expect("pod.down", &worktree)["pod"], up["pod"]);
}

#[test]
fn a_killed_supervisor_is_told_and_so_is_the_end_of_its_services() {
    let home = Home::new();
    let worktree = home.worktree("wt", &quiet());
    home.run("up", &worktree, 0);
    let watcher = home.watch();
    let snapshot = watcher.next();
    let supervisor = &snapshot["pods"][0]["supervisor"];
    kill(&supervisor["process"]);

    let exited = watcher.expect("supervisor.exited", &worktree);
    assert_eq!(exited["supervisor"]["state"], "gone");
    assert_eq!(exited["supervisor"]["process"], supervisor["process"]);
    let service = &exited["services"][0];
    assert_eq!(service["name"], "web");
    // Where the system does not end it together with the supervisor.
    if cfg!(target_os = "macos") {
        assert_eq!(service["state"], "orphaned");
        kill(&service["process"]);
    }
    let gone = watcher.expect("service.exited", &worktree);
    assert_eq!(gone["service"]["state"], "gone");
    assert_eq!(gone["service"]["process"], service["process"]);

    // That is all there is to tell before the end of the pod.
    home.run("down", &worktree, 0);
    watcher.expect("pod.down", &worktree);
}

/// `down` was interrupted before it came to the service. Nobody works on the pod any more, so what happens
/// to it is news again.
#[test]
fn a_crash_after_an_interrupted_down_is_told_as_one() {
    let home = Home::new();
    let worktree = home.worktree("wt", &until_go());
    home.run("up", &worktree, 0);
    let watcher = home.watch();
    let snapshot = watcher.next();
    let pod = &snapshot["pods"][0];

    let id = pod["pod"]["id"].as_str().unwrap();
    let path = home.base.join("home/pods").join(id).join("pod.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta["unfinished"] = json!("down");
    fs::write(&path, meta.to_string()).unwrap();
    let failed = watcher.expect("pod.failed", &worktree);
    assert_eq!(failed["pod"]["unfinished"], "down");

    fs::write(worktree.join("go"), "").unwrap();
    let exited = watcher.expect("service.exited", &worktree);
    assert_eq!(exited["service"]["state"], "exited");
    assert_eq!(exited["service"]["exit"], json!({ "code": 3 }));

    kill(&pod["supervisor"]["process"]);
    let exited = watcher.expect("supervisor.exited", &worktree);
    assert_eq!(exited["services"], json!([]));
    home.run("down", &worktree, 0);
    watcher.expect("pod.down", &worktree);
}

/// On Windows a process keeps its working directory from being removed. Elsewhere only Linux tells where
/// it is.
#[test]
fn a_watcher_does_not_stay_where_it_was_started() {
    let home = Home::new();
    let dir = home.base.join("elsewhere");
    fs::create_dir(&dir).unwrap();
    let watcher = home.watch_from(&dir);
    assert_eq!(watcher.next()["event"], "snapshot");
    #[cfg(target_os = "linux")]
    {
        let cwd = fs::read_link(format!("/proc/{}/cwd", watcher.child.id())).unwrap();
        assert_eq!(cwd, home.base.join("home"));
    }
    fs::remove_dir(&dir).unwrap();
}

/// Not on Windows, where the home cannot be moved while the watcher is in it.
#[cfg(unix)]
#[test]
fn a_home_that_goes_away_ends_it_and_no_pod_is_told_to_be_gone() {
    let home = Home::new();
    let worktree = home.worktree("wt", &quiet());
    home.run("up", &worktree, 0);
    let mut watcher = home.watch();
    watcher.next();
    let (there, away) = (home.base.join("home"), home.base.join("away"));
    fs::rename(&there, &away).unwrap();
    let line = watcher.lines.recv_timeout(PATIENCE).unwrap();
    fs::rename(&away, &there).unwrap();
    let doc: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(doc["error"]["code"], "failed", "{doc:#}");
    assert_eq!(watcher.child.wait().unwrap().code(), Some(1));
}

#[test]
fn gc_and_a_failed_up_are_told_apart_from_down() {
    let home = Home::new();
    let gone = home.worktree("gone", &quiet());
    home.run("up", &gone, 0);
    let watcher = home.watch();
    let snapshot = watcher.next();
    assert_eq!(snapshot["pods"][0]["pod"]["worktree"], json!(gone));

    let failing = home.worktree(
        "failing",
        "[[command]]\nname = \"app\"\ncreate = [\"branchpod-test-no-such-program\"]\n",
    );
    home.run("up", &failing, 1);
    let failed = watcher.expect("pod.failed", &failing);
    assert_eq!(failed["pod"]["unfinished"], "up");
    home.run("down", &failing, 0);
    watcher.expect("pod.down", &failing);

    // On Windows a service keeps its working directory in place.
    kill(&snapshot["pods"][0]["services"][0]["process"]);
    watcher.expect("service.exited", &gone);
    let deadline = Instant::now() + PATIENCE;
    while let Err(e) = fs::rename(&gone, gone.with_extension("old")) {
        assert!(Instant::now() < deadline, "{e}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = home.bp(&["gc"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    watcher.expect("gc.cleaned", &gone);
}

/// Nothing happens in the home, so it is the heartbeat that finds out.
#[test]
fn a_watcher_that_nobody_reads_ends() {
    let home = Home::new();
    let mut child = home
        .command(&["events", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert!(line.contains("\"snapshot\""), "{line}");
    drop(out);
    let deadline = Instant::now() + PATIENCE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("it still runs");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

#[test]
fn a_home_that_cannot_be_watched_is_an_error_in_one_line() {
    let home = Home::new();
    fs::create_dir(home.base.join("home")).unwrap();
    fs::write(home.base.join("home").join("pods"), "").unwrap();
    let out = home.bp(&["events", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    let doc: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["error"]["code"], "failed");
    assert!(!out.stderr.is_empty());
}

#[test]
fn json_must_be_asked_for() {
    let home = Home::new();
    let out = home.bp(&["events"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty());
}
