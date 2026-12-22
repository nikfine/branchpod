//! The contract with agents and hooks: the documents of `--json`, the codes of errors and the exit
//! codes. What `status` tells about services is in `status.rs`.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

mod common;

struct Setup {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    worktree: PathBuf,
}

impl Setup {
    /// A repository, with this configuration if there is one.
    fn new(config: Option<&str>) -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let worktree = base.join("wt \u{e9}");
        fs::create_dir(&worktree).unwrap();
        let git = Command::new("git")
            .arg("-C")
            .arg(&worktree)
            .args(["init", "-q"])
            .status();
        assert!(git.unwrap().success());
        let s = Setup {
            _tmp: tmp,
            base,
            worktree,
        };
        if let Some(config) = config {
            s.configure(config);
        }
        s
    }

    fn doctor_repo(config: Option<&str>) -> Setup {
        let s = Setup::new(config);
        // Global excludes (even branchpod.toml itself) are not part of the fixture.
        let excludes = s.base.join("empty-excludes");
        fs::write(&excludes, "").unwrap();
        assert!(
            Command::new("git")
                .current_dir(&s.worktree)
                .args(["config", "core.excludesFile"])
                .arg(excludes)
                .status()
                .unwrap()
                .success()
        );
        s
    }

    fn configure(&self, config: &str) {
        let text = format!("version = 1\n{config}");
        fs::write(self.worktree.join("branchpod.toml"), text).unwrap();
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn bp(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        cmd.env("BRANCHPOD_HOME", self.home())
            .env_remove("BP_LOG")
            .env_remove("BP_MAX_PODS")
            .env_remove("BP_MIN_FREE_MEMORY");
        cmd
    }

    fn ls(&self, json: bool) -> String {
        let mut cmd = self.bp();
        cmd.current_dir(&self.base).arg("ls");
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn inventory(&self) -> Value {
        serde_json::from_str(&self.ls(true)).unwrap()
    }

    /// Exit code, stdout and stderr.
    fn run(&self, args: &[&OsStr]) -> (i32, String, String) {
        let out = self.bp().args(args).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (
            out.status.code().unwrap(),
            text(&out.stdout),
            text(&out.stderr),
        )
    }

    /// Exit code, document and stderr of `command --json` for `path`.
    fn json_of(&self, command: &str, path: &Path) -> (i32, Value, String) {
        let args = [command.as_ref(), "--json".as_ref(), path.as_os_str()];
        let (code, stdout, stderr) = self.run(&args);
        let document: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{command}: {e}: {stdout}{stderr}"));
        assert_eq!(document["schema"], 1);
        (code, document, stderr)
    }

    fn json(&self, command: &str) -> (i32, Value, String) {
        self.json_of(command, &self.worktree)
    }

    fn exit_code_into(&self, args: &[&str], stdout: std::process::Stdio) -> i32 {
        let status = self
            .bp()
            .args(args)
            .arg(&self.worktree)
            .stdout(stdout)
            .status();
        status.unwrap().code().unwrap()
    }

    fn path(&self) -> &str {
        self.worktree.to_str().unwrap()
    }

    /// `branchpod <command> <path>`, as hints have it.
    fn command(&self, command: &str) -> String {
        let quote = if cfg!(windows) { '"' } else { '\'' };
        format!("branchpod {command} {quote}{}{quote}", self.path())
    }

    /// A pod as an earlier `up` might have recorded it.
    fn record(&self, ledger: &[Value]) {
        let dir = self.home().join("pods").join("wt-00000000");
        fs::create_dir_all(&dir).unwrap();
        let meta = json!({ "v": 1, "id": "wt-00000000", "worktree": self.worktree });
        fs::write(dir.join("pod.json"), meta.to_string()).unwrap();
        let lines: Vec<String> = ledger.iter().map(|entry| format!("{entry}\n")).collect();
        fs::write(dir.join("ledger.jsonl"), lines.concat()).unwrap();
    }
}

fn entry(kind: &str, name: &str, op: &str, data: Value) -> Value {
    json!({ "v": 1, "ts_ms": 1, "kind": kind, "name": name, "op": op, "data": data })
}

/// TOML array (and JSON) that runs a script of the platform's shell.
fn script(windows: &str, unix: &str) -> String {
    let argv = if cfg!(windows) {
        ["cmd", "/d", "/c", windows]
    } else {
        ["sh", "-e", "-c", unix]
    };
    json!(argv).to_string()
}

const PORT: &str = "[port.web]\nrange = [41000, 41999]\n";

fn keys(value: &Value) -> Vec<&str> {
    let object = value.as_object().unwrap();
    object.keys().map(String::as_str).collect()
}

#[test]
fn ls_lists_all_projects_outside_git_in_id_order_without_command_data() {
    let a = Setup::new(Some(PORT));
    assert_eq!(a.inventory(), json!({"schema": 1, "pods": []}));
    assert_eq!(a.ls(false), "POD  STATE     PORTS  WORKTREE\n0 pods\n");
    assert!(!a.home().join("pods").exists());
    let echo = script("echo private-output", "echo private-output");
    let b = Setup::new(Some(&format!("[[command]]\nname='app'\ncreate={echo}\n")));
    let (code, first, stderr) = a.json("up");
    assert_eq!(code, 0, "{stderr}");
    assert!(a.ls(false).ends_with("1 pod: 1 healthy\n"));
    let (code, second, stderr) = a.json_of("up", &b.worktree);
    assert_eq!(code, 0, "{stderr}");
    let id = first["pod"]["id"].as_str().unwrap();
    let other = second["pod"]["id"].as_str().unwrap();
    let port = &first["resources"][0]["data"]["port"];
    let mut pods = [
        json!({"id": id, "worktree": a.worktree, "state": "healthy", "ports": {"web": port}}),
        json!({"id": other, "worktree": b.worktree, "state": "healthy", "ports": {}}),
    ];
    pods.sort_by(|x, y| x["id"].as_str().cmp(&y["id"].as_str()));
    assert_eq!(a.inventory(), json!({"schema": 1, "pods": pods}));
    let text = a.ls(false);
    let table = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        table.contains(&format!("{id} healthy web={port} {}", a.path())),
        "{text}"
    );
    assert!(
        table.contains(&format!("{other} healthy - {}", b.path())),
        "{text}"
    );
    assert!(text.ends_with("2 pods: 2 healthy\n"));
    assert!(!text.contains("private-output"));

    fs::rename(&b.worktree, b.base.join("moved")).unwrap();
    let other_row = usize::from(other > id);
    pods[other_row]["state"] = json!("orphaned");
    assert!(a.ls(false).ends_with("2 pods: 1 healthy, 1 orphaned\n"));
    assert_eq!(a.inventory()["pods"], json!(pods));
    fs::write(&b.worktree, "not a directory").unwrap();
    pods[other_row]["state"] = json!("unknown");
    pods[other_row]["error"] = json!({"code": "worktree"});
    assert_eq!(a.inventory()["pods"], json!(pods));

    // With the whole parent gone the drive may just be offline.
    drop(b);
    assert_eq!(a.inventory()["pods"], json!(pods));
    let dir = a.home().join("pods").join(other);
    fs::write(dir.join("ledger.jsonl"), "private-corrupt-data\n").unwrap();
    pods[other_row]["error"] = json!({"code": "record"});
    assert_eq!(a.inventory()["pods"], json!(pods));
    fs::write(dir.join("pod.json"), "private-corrupt-data").unwrap();
    pods[other_row]["worktree"] = Value::Null;
    pods[other_row]["error"] = json!({"code": "metadata"});
    assert_eq!(a.inventory()["pods"], json!(pods));
    let text = a.ls(false);
    assert!(text.ends_with("2 pods: 1 healthy, 1 unknown\n"));
    assert!(!text.contains("private-corrupt-data"));
}

#[test]
fn ls_traces_an_empty_home_without_changing_json() {
    let s = Setup::new(None);
    let path = s.base.join("trace.json");
    let (code, stdout, stderr) = s.run(&[
        "-v".as_ref(),
        "--trace".as_ref(),
        path.as_os_str(),
        "ls".as_ref(),
        "--json".as_ref(),
    ]);
    assert_eq!(code, 0, "{stderr}");
    let doc: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(doc, json!({"schema": 1, "pods": []}));
    assert!(stderr.contains("INFO ls"), "{stderr}");
    let spans: Vec<Value> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(
        spans
            .iter()
            .any(|row| row["name"] == "ls" && row["ph"] == "X")
    );
}

#[test]
fn ls_reports_a_failed_home_scan_as_a_command_error() {
    let s = Setup::new(None);
    fs::create_dir(s.home()).unwrap();
    fs::write(s.home().join("pods"), "not a directory").unwrap();
    let (code, stdout, _) = s.run(&["ls".as_ref(), "--json".as_ref()]);
    assert_eq!(code, 1);
    let doc: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["error"]["code"], "failed");
}

#[test]
fn a_pod_from_up_to_down() {
    let echo = script("echo v1", "echo v1");
    let s = Setup::new(Some(&format!(
        "{PORT}[[command]]\nname = 'app'\ncreate = {echo}\n"
    )));
    let (code, up, stderr) = s.json("up");
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        keys(&up),
        ["outcome", "pod", "resources", "schema", "warnings"]
    );
    assert_eq!(up["outcome"], "created");
    let id = up["pod"]["id"].as_str().unwrap();
    let pod = json!({ "id": id, "worktree": s.worktree, "main_checkout": s.worktree });
    assert_eq!(up["pod"], pod);
    let port = up["resources"][0]["data"]["port"].as_u64().unwrap();
    assert!((41000..42000).contains(&port));
    let resources = json!([
        { "kind": "port", "name": "web", "status": "live", "data": { "port": port } },
        { "kind": "command", "name": "app", "status": "live", "data": { "stdout": "v1" } },
    ]);
    assert_eq!(up["resources"], resources);
    assert_eq!(up["warnings"], json!([]));
    // The progress is what is on stdout otherwise.
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 4, "{stderr}");
    assert!(lines[0].starts_with("pod ") && lines[1].starts_with("  port "));
    assert_eq!(lines[3], "up");

    let (code, again, _) = s.json("up");
    assert_eq!((code, &again["outcome"]), (0, &json!("already_up")));
    assert_eq!(again["resources"], resources);

    let (code, status, stderr) = s.json("status");
    assert_eq!((code, stderr.as_str()), (0, ""));
    let health = json!({ "state": "healthy", "problems": [] });
    assert_eq!(
        status,
        json!({
            "schema": 1, "path": s.path(), "pod": pod, "resources": resources, "health": health,
        })
    );

    let (code, down, stderr) = s.json("down");
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        down,
        json!({
            "schema": 1, "outcome": "clean", "path": s.path(), "pod": pod,
            "resources": [
                { "kind": "command", "name": "app", "outcome": "nothing_to_undo" },
                { "kind": "port", "name": "web", "outcome": "destroyed" },
            ],
        })
    );
    assert!(stderr.ends_with("\nclean\n"), "{stderr}");

    let (code, down, _) = s.json("down");
    let nothing = json!({
        "schema": 1, "outcome": "no_pod", "path": s.path(), "pod": null, "resources": [],
    });
    assert_eq!((code, down), (0, nothing));
}

#[test]
fn readiness_does_not_mix_output_or_arguments_into_json() {
    common::enter_harmless_job();
    let run = if cfg!(windows) {
        r#"['cmd', '/d', '/c', 'echo private-{{port.web}} & echo blocked 1>&2 & exit 7']"#
    } else {
        r#"['sh', '-c', 'echo private-{{port.web}}; echo blocked >&2; exit 7']"#
    };
    let config = format!(
        "[port.web]\nrange = [41000,41999]\n[readiness]\nrun = {run}\ntimeout_seconds = 10\n"
    );
    let s = Setup::new(Some(&config));
    // No services: do not run the failing hook.
    assert_eq!(s.json("up").0, 0);
    assert_eq!(s.json("down").0, 0);
    s.configure(&format!(
        "{config}[[service]]\nname = 'web'\nrun = ['never-start']"
    ));
    let (code, doc, stderr) = s.json("up");
    assert_eq!(code, 1);
    assert_eq!(doc["error"]["code"], "incomplete");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("readiness") && message.contains("blocked"),
        "{message}"
    );
    assert!(!format!("{doc}{stderr}").contains("private-"));
    assert_eq!(s.json("down").0, 0);
}

#[test]
fn up_that_stops_midway_is_incomplete_and_then_refused() {
    let fail = script("echo boom 1>&2 & exit 3", "echo boom >&2; exit 3");
    let s = Setup::new(Some(&format!(
        "{PORT}[[command]]\nname = 'app'\ncreate = {fail}\n"
    )));
    let (code, up, stderr) = s.json("up");
    assert_eq!(code, 1);
    assert_eq!(keys(&up), ["error", "pod", "resources", "schema"]);
    assert_eq!(up["pod"]["worktree"], s.path());
    assert_eq!(up["resources"][0]["status"], "live");
    assert_eq!(up["resources"][1]["status"], "failed");
    let error = &up["error"];
    assert_eq!(error["code"], "incomplete");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("boom"), "{message}");
    assert!(!message.contains("resources recorded"), "{message}");
    let (down, again) = (s.command("down"), s.command("up"));
    let hint =
        format!("fix the cause and take the pod down: {down}\nand then run it again: {again}");
    assert_eq!(error["hint"], hint);
    // In the words of stderr.
    let last: Vec<String> = hint.lines().map(|l| format!("branchpod: {l}\n")).collect();
    assert!(stderr.ends_with(&last.concat()), "{stderr}");

    let (code, refused, _) = s.json("up");
    assert_eq!((code, &refused["error"]["code"]), (1, &json!("down_first")));
    assert_eq!(refused["resources"], up["resources"]);
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("already has resources recorded") && !message.contains('\n'),
        "{message}"
    );
    assert_eq!(
        refused["error"]["hint"],
        format!("take the pod down first: {down}\nand then run it again: {again}")
    );
    assert_eq!(s.json("down").0, 0);
}

/// Complete on its own: the cause, the pod and what to run, also if `up` was called without a path.
#[test]
fn up_with_a_changed_config_says_so_and_what_it_takes() {
    let s = Setup::new(Some(PORT));
    let (_, up, _) = s.json("up");
    let id = up["pod"]["id"].as_str().unwrap();
    s.configure(&PORT.replace("41999", "41998"));
    let message = format!(
        "the config has changed since pod {id} was created; the new one takes effect after `down` \
         and `up`"
    );
    let hint = format!(
        "take the pod down first (this deletes edited copies and whatever its commands created): {}\n\
         and then run it again: {}",
        s.command("down"),
        s.command("up")
    );
    let lines: Vec<String> = format!("{message}\n{hint}")
        .lines()
        .map(|l| format!("branchpod: {l}\n"))
        .collect();
    let inside = s.worktree.join("sub");
    fs::create_dir(&inside).unwrap();
    for json in [false, true] {
        let out = s
            .bp()
            .arg("up")
            .args(json.then_some("--json"))
            .current_dir(&inside)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !json {
            assert_eq!(stderr, lines.concat());
            continue;
        }
        assert!(stderr.ends_with(&lines.concat()), "{stderr}");
        let refused: Value = serde_json::from_slice(&out.stdout).unwrap();
        let error = json!({ "code": "down_first", "message": message, "hint": hint });
        assert_eq!(refused["error"], error);
        assert_eq!(refused["resources"], up["resources"]);
    }
    assert_eq!(s.json("down").0, 0);
}

/// Nothing has to be taken down for that.
#[test]
fn up_again_that_fails_can_simply_be_repeated() {
    let create = script("echo v1", "echo v1");
    let start = script(
        "if exist broken exit 3",
        "if [ -e broken ]; then exit 3; fi",
    );
    let s = Setup::new(Some(&format!(
        "[[command]]\nname = 'app'\ncreate = {create}\nstart = {start}\n"
    )));
    assert_eq!(s.json("up").0, 0);
    fs::write(s.worktree.join("broken"), "").unwrap();
    let (code, up, _) = s.json("up");
    assert_eq!(
        (code, &up["error"]["code"]),
        (1, &json!("failed")),
        "{up:#}"
    );
    assert_eq!(up["resources"][0]["status"], "live");
    let hint = format!("fix the cause and run it again: {}", s.command("up"));
    assert_eq!(up["error"]["hint"], hint);
    fs::remove_file(s.worktree.join("broken")).unwrap();
    assert_eq!(s.json("up").1["outcome"], "already_up");
    assert_eq!(s.json("down").0, 0);
}

/// Only the error: there is no pod to talk about.
fn assert_error(result: (i32, Value, String), code: &str, what: &str) {
    let (exit, document, stderr) = result;
    assert_eq!(exit, 1, "{what}");
    assert_eq!(keys(&document), ["error", "schema"], "{what}");
    assert_eq!(keys(&document["error"]), ["code", "message"], "{what}");
    assert_eq!(document["error"]["code"], code, "{what}: {document:#}");
    let message = document["error"]["message"].as_str().unwrap();
    // After the line that names the pod, if it got that far.
    let last = format!("branchpod: {message}\n");
    assert!(stderr.ends_with(&last), "{what}: {stderr}");
}

#[test]
fn a_wrong_path_is_not_a_worktree() {
    let s = Setup::new(None);
    let plain = s.base.join("plain");
    fs::create_dir(&plain).unwrap();
    for path in [plain, s.base.join("missing"), "$WORKTREE_PATH".into()] {
        for command in ["up", "config"] {
            let what = format!("{command} {}", path.display());
            assert_error(s.json_of(command, &path), "not_a_worktree", &what);
        }
    }
    // These find a pod without its worktree, so only a path inside of one is wrong.
    s.record(&[]);
    let inside = s.worktree.join("sub");
    fs::create_dir(&inside).unwrap();
    for command in ["down", "status"] {
        assert_error(s.json_of(command, &inside), "not_a_worktree", command);
        let unexpanded = s.json_of(command, "%WORKTREE_PATH%".as_ref());
        assert_error(unexpanded, "not_a_worktree", command);
    }
}

#[test]
fn the_main_checkout_is_the_wrong_path_for_file_rules() {
    let s = Setup::new(Some("[[file]]\npath = '.env'\nmode = 'copy'\n"));
    let (code, up, stderr) = s.json("up");
    assert_eq!((code, &up["error"]["code"]), (1, &json!("not_a_worktree")));
    let hint = "pass the path of a linked worktree instead";
    assert_eq!(up["error"]["hint"], hint);
    assert!(
        stderr.ends_with(&format!("\nbranchpod: {hint}\n")),
        "{stderr}"
    );
}

/// A command `app` whose `destroy`, a script, needs the output of `create`.
fn needs_its_output(create: &str, destroy: &str) -> String {
    format!("[[command]]\nname = 'app'\ncreate = {create}\ndestroy = {destroy}\n")
}

/// `down` does not send the caller round in circles.
fn assert_left_for_good(s: &Setup) {
    for _ in 0..2 {
        let (code, down, stderr) = s.json("down");
        assert_eq!((code, &down["outcome"]), (3, &json!("left")), "{stderr}");
        let app = &down["resources"][0];
        assert_eq!(keys(app), ["error", "kind", "name", "outcome"]);
        let error = app["error"].as_str().unwrap();
        assert!(
            error.contains("remove it by hand") && error.contains("a worktree at another path"),
            "{error}"
        );
        let hint = "remove by hand what still exists, and use a worktree at another path";
        assert_eq!(down["hint"], hint);
    }
}

const TOUCH: [&str; 2] = [
    "echo {{command.app.stdout}}>destroyed",
    "echo {{command.app.stdout}} > destroyed",
];

#[test]
fn what_can_never_be_destroyed_has_another_way_out() {
    let destroy = script(TOUCH[0], TOUCH[1]);
    for create in [
        // Several lines, and whatever succeeds without an output that can be used.
        script("echo a& echo b& exit 3", "echo a; echo b; exit 3"),
        script("exit 0", "exit 0"),
    ] {
        let s = Setup::new(Some(&needs_its_output(&create, &destroy)));
        assert_eq!(s.json("up").1["error"]["code"], "incomplete");
        assert_left_for_good(&s);
        assert!(!s.worktree.join("destroyed").exists());
    }
}

/// Nobody knows how far it came, or what it would have printed.
#[test]
fn a_command_that_was_at_work_when_up_was_killed_is_left() {
    let create = script(
        "echo x>started& ping -n 3 127.0.0.1 >nul& echo x>ended",
        "echo x > started; sleep 2; echo x > ended",
    );
    let destroy = script(TOUCH[0], TOUCH[1]);
    let s = Setup::new(Some(&needs_its_output(&create, &destroy)));
    let wait_for = |name: &str| {
        let file = s.worktree.join(name);
        for _ in 0..400 {
            if file.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("{name} never appeared");
    };
    let mut up = s
        .bp()
        .arg("up")
        .arg(&s.worktree)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for("started");
    up.kill().unwrap();
    up.wait().unwrap();
    assert_eq!(s.json("status").1["resources"][0]["status"], "pending");
    assert_left_for_good(&s);
    // It is still at work in the worktree.
    wait_for("ended");
    assert!(!s.worktree.join("destroyed").exists());
}

/// `docker run -d` does so when the container cannot be started.
#[test]
fn what_a_failed_command_printed_is_used_to_destroy_what_it_left() {
    let create = script(
        "mkdir made& echo x>made\\file& echo made& exit 3",
        "mkdir made; echo x > made/file; echo made; exit 3",
    );
    // `rmdir` of `cmd` alone does not set the exit code.
    let destroy = script(
        "rmdir {{command.app.stdout}} || exit 3",
        "rmdir {{command.app.stdout}}",
    );
    let s = Setup::new(Some(&needs_its_output(&create, &destroy)));
    let (code, up, _) = s.json("up");
    assert_eq!((code, &up["error"]["code"]), (1, &json!("incomplete")));
    let app = &up["resources"][0];
    assert_eq!(
        (&app["status"], &app["data"]),
        (&json!("failed"), &json!({}))
    );

    // Left like any other at first: the directory is not empty.
    let (code, down, stderr) = s.json("down");
    assert_eq!((code, &down["outcome"]), (3, &json!("left")), "{stderr}");
    let hint = format!("fix the cause and run it again: {}", s.command("down"));
    assert_eq!(down["hint"], hint);
    let app = &down["resources"][0];
    assert_eq!(keys(app), ["error", "kind", "name", "outcome"]);
    fs::remove_file(s.worktree.join("made").join("file")).unwrap();
    let (code, down, stderr) = s.json("down");
    assert_eq!((code, &down["outcome"]), (0, &json!("clean")), "{stderr}");
    // It need not have been an id. What it was is not shown.
    let app = &down["resources"][0];
    assert_eq!(keys(app), ["kind", "name", "notice", "outcome"]);
    assert_eq!(app["outcome"], "destroyed");
    let notice = app["notice"].as_str().unwrap();
    assert!(
        notice.contains("run with what it had printed") && !notice.contains("made"),
        "{notice}"
    );
    let line = format!("\nbranchpod: command app: {notice}\n");
    assert!(stderr.contains(&line), "{stderr}");
    assert!(!s.worktree.join("made").exists());
}

#[test]
fn a_failed_command_that_printed_nothing_is_nothing_to_undo_but_said_so() {
    let destroy = script(TOUCH[0], TOUCH[1]);
    let silent = script("echo boom 1>&2& exit 3", "echo boom >&2; exit 3");
    let missing = json!(["bp-no-such-program-7f3a"]).to_string();
    for create in [silent, missing] {
        let s = Setup::new(Some(&needs_its_output(&create, &destroy)));
        assert_eq!(s.json("up").1["error"]["code"], "incomplete");
        let (code, down, stderr) = s.json("down");
        assert_eq!((code, &down["outcome"]), (0, &json!("clean")), "{stderr}");
        let app = &down["resources"][0];
        assert_eq!(keys(app), ["kind", "name", "notice", "outcome"]);
        assert_eq!(app["outcome"], "nothing_to_undo");
        let notice = app["notice"].as_str().unwrap();
        assert!(notice.contains("printed nothing on stdout"), "{notice}");
        let line = format!("\nbranchpod: command app: {notice}\n");
        assert!(stderr.contains(&line), "{stderr}");
        assert!(!s.worktree.join("destroyed").exists());
        assert_eq!(s.json("down").1["outcome"], "no_pod");
    }
}

#[test]
fn nobody_reading_is_fine_for_commands_that_only_look() {
    let s = Setup::new(Some(PORT));
    for args in [
        &["config"][..],
        &["config", "--json"],
        &["status", "--json"],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        assert_eq!(s.exit_code_into(args, writer.into()), 0, "{args:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_document_that_cannot_be_written_is_an_error_for_commands_that_only_look() {
    let s = Setup::new(Some(PORT));
    for (command, expected) in [("config", 1), ("status", 1), ("up", 0), ("down", 0)] {
        let full = fs::File::options().write(true).open("/dev/full").unwrap();
        let code = s.exit_code_into(&[command, "--json"], full.into());
        assert_eq!(code, expected, "{command}");
    }
}

#[test]
fn doctor_checks_main_sources_with_the_linked_worktrees_rules() {
    let s = Setup::doctor_repo(None);
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(&s.worktree)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "initial",
    ]);
    git(&["worktree", "add", "-q", "--detach", "../linked"]);
    let linked = s.base.join("linked");
    fs::write(
        linked.join("branchpod.toml"),
        r#"version = 1
[[file]]
path = "dest"
source = 'cache\.\kept'
mode = "copy"
optional = true
[[file]]
path = "cache/skip"
mode = "ignore"
[[file]]
path = "mixed/skip"
mode = "ignore"
"#,
    )
    .unwrap();
    fs::write(
        s.worktree.join(".gitignore"),
        "cache/\nmixed/\n*.log\ndest\n",
    )
    .unwrap();
    for dir in ["normal", "cache/skip", "cache/big/deep", "mixed"] {
        fs::create_dir_all(s.worktree.join(dir)).unwrap();
    }
    for file in [
        "normal/plain",
        "normal/a b.log",
        "cache/kept",
        "cache/skip/a",
        "cache/skipper",
        "cache/big/deep/a",
        "dest",
        "mixed/tracked",
        "mixed/skip",
        "mixed/other",
    ] {
        fs::write(s.worktree.join(file), "").unwrap();
    }
    git(&["add", "-f", "mixed/tracked"]);
    let (code, doc, stderr) = s.json_of("doctor", &linked);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        doc["uncovered"],
        json!([
            "cache/big/",
            "cache/skipper",
            "dest",
            "mixed/other",
            "normal/a b.log"
        ])
    );
    // Diagnostics only: doctor creates no pod or registry.
    assert!(
        fs::read_dir(s.home())
            .unwrap()
            .all(|e| e.unwrap().file_name() == "runs")
    );
}

#[test]
fn doctor_does_not_expand_a_link_inside_an_ignored_directory() {
    let s = Setup::doctor_repo(Some("[[file]]\npath = 'cache/link/skip'\nmode = 'ignore'"));
    fs::write(s.worktree.join(".gitignore"), "cache/\n").unwrap();
    fs::create_dir(s.worktree.join("cache")).unwrap();
    let outside = s.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret"), "").unwrap();
    let link = s.worktree.join("cache/link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside, link).unwrap();
    #[cfg(windows)]
    junction::create(&outside, &link).unwrap();
    let (code, doc, stderr) = s.json("doctor");
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(doc["uncovered"], json!(["cache/link"]));
}

#[cfg(unix)]
#[test]
fn doctor_preserves_newlines_in_names() {
    let s = Setup::doctor_repo(Some(""));
    fs::write(s.worktree.join(".gitignore"), "*.log\n").unwrap();
    assert_eq!(s.json("doctor").1["uncovered"], json!([]));
    fs::write(s.worktree.join("a\nb.log"), "").unwrap();
    assert_eq!(s.json("doctor").1["uncovered"], json!(["a\nb.log"]));
    let (code, text, _) = s.run(&["doctor".as_ref(), s.worktree.as_os_str()]);
    assert_eq!(code, 0);
    assert_eq!(text.trim_end(), r#""a\nb.log""#);
}

// macOS can reject the name before Git or doctor ever sees it.
#[cfg(target_os = "linux")]
#[test]
fn doctor_refuses_non_utf8_names() {
    use std::os::unix::ffi::OsStrExt;
    let s = Setup::doctor_repo(Some(""));
    fs::write(s.worktree.join(".gitignore"), "*.log\n").unwrap();
    fs::write(s.worktree.join(OsStr::from_bytes(b"bad\xff.log")), "").unwrap();
    let (code, doc, stderr) = s.json("doctor");
    assert_eq!(code, 1);
    assert!(stderr.contains("non-UTF-8"), "{stderr}");
    assert!(doc.get("uncovered").is_none());
}

#[test]
fn doctor_uses_the_requested_repository_even_from_a_git_hook() {
    let target = Setup::doctor_repo(Some(""));
    let other = Setup::doctor_repo(Some(""));
    for (repo, name) in [(&target, "wanted.log"), (&other, "foreign.log")] {
        fs::write(repo.worktree.join(".gitignore"), "*.log\n").unwrap();
        fs::write(repo.worktree.join(name), "").unwrap();
    }
    let out = target
        .bp()
        .args(["doctor", "--json"])
        .arg(&target.worktree)
        .env("GIT_DIR", other.worktree.join(".git"))
        .env("GIT_WORK_TREE", &other.worktree)
        .env("GIT_COMMON_DIR", other.worktree.join(".git"))
        .env("GIT_INDEX_FILE", other.worktree.join(".git/index"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["uncovered"], json!(["wanted.log"]));
}

#[test]
fn doctor_respects_the_filesystems_case_rules_and_preserves_spelling() {
    let s = Setup::doctor_repo(Some("[[file]]\npath = 'cache/kept'\nmode = 'ignore'"));
    fs::write(s.worktree.join(".gitignore"), "Cache/\n").unwrap();
    let dir = s.worktree.join("Cache");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("Kept"), "").unwrap();
    fs::write(dir.join("Other"), "").unwrap();
    let case_sensitive = !s.worktree.join("cache").exists();
    let expected = if case_sensitive {
        json!(["Cache/"])
    } else {
        json!(["Cache/Other"])
    };
    assert_eq!(s.json("doctor").1["uncovered"], expected);
    if case_sensitive {
        s.configure("[[file]]\npath = 'Cache/kept'\nmode = 'ignore'");
        fs::hard_link(dir.join("Kept"), dir.join("kept")).unwrap();
        assert_eq!(
            s.json("doctor").1["uncovered"],
            json!(["Cache/Kept", "Cache/Other"])
        );
    }
}

#[cfg(unix)]
#[test]
fn doctor_rejects_git_warnings_instead_of_reporting_partial_results() {
    let s = Setup::doctor_repo(Some(""));
    // Git warns and skips a symlinked ignore file, even when the test runs as root.
    std::os::unix::fs::symlink("missing", s.worktree.join(".gitignore")).unwrap();
    fs::write(s.worktree.join(".git/info/exclude"), "ignored\n").unwrap();
    fs::write(s.worktree.join("ignored"), "").unwrap();
    let (code, doc, stderr) = s.json("doctor");
    assert_eq!(code, 1);
    assert!(stderr.contains("git status may be incomplete"), "{stderr}");
    assert!(doc.get("uncovered").is_none());
}

#[cfg(unix)]
#[test]
fn doctor_quotes_a_filename_equal_to_its_empty_message() {
    let s = Setup::doctor_repo(Some(""));
    let message = "No uncovered ignored paths.";
    fs::write(s.worktree.join(".gitignore"), message).unwrap();
    fs::write(s.worktree.join(message), "").unwrap();
    let (code, text, _) = s.run(&["doctor".as_ref(), s.worktree.as_os_str()]);
    assert_eq!(code, 0);
    assert_eq!(text.trim_end(), format!("{message:?}"));
}

#[test]
fn a_missing_configuration_is_told_from_an_invalid_one() {
    let s = Setup::new(None);
    assert_error(s.json("config"), "no_config", "config");
    let (code, up, _) = s.json("up");
    assert_eq!((code, &up["error"]["code"]), (1, &json!("no_config")));
    assert_eq!(up["resources"], json!([]));
    let hint = "nothing to do, unless this project should use branchpod";
    assert_eq!(up["error"]["hint"], hint);

    let utf16: Vec<u8> = [0xff, 0xfe, b'v', 0].into();
    let file = s.worktree.join("branchpod.toml");
    for text in [b"version = 1\nnonsense = 1\n", &b"version = "[..], &utf16] {
        fs::write(&file, text).unwrap();
        let what = String::from_utf8_lossy(text);
        assert_error(s.json("config"), "config_invalid", &what);
        let (code, up, _) = s.json("up");
        assert_eq!((code, &up["error"]["code"]), (1, &json!("config_invalid")));
    }

    // Valid, but it cannot be brought up like that: nothing is left either.
    s.configure("[[command]]\nname = 'app'\ncreate = ['x', '{{port.wbe}}']\n");
    let (code, config, _) = s.json("config");
    assert_eq!((code, &config["config"]["version"]), (0, &json!(1)));
    let (code, up, _) = s.json("up");
    assert_eq!((code, &up["error"]["code"]), (1, &json!("failed")));
    assert_eq!(up["resources"], json!([]));
    assert_eq!(s.json("down").1["outcome"], "no_pod");
}

#[test]
fn a_pod_that_cannot_be_read_is_an_error() {
    let s = Setup::new(None);
    s.record(&[json!({ "kind": "bogus" }), json!({})]);
    for command in ["down", "status"] {
        assert_error(s.json(command), "failed", command);
    }
}

#[test]
fn what_down_leaves_is_told_with_the_reason() {
    let s = Setup::new(None);
    let destroy = |ok| json!(["git", if ok { "--version" } else { "--no-such-option" }]);
    let command = |ok| json!({ "create": ["x"], "destroy": destroy(ok) });
    s.record(&[
        entry("command", "stuck", "intent", command(false)),
        entry("command", "app", "intent", command(true)),
    ]);
    let (code, down, stderr) = s.json("down");
    assert_eq!(code, 3, "{stderr}");
    assert_eq!(
        keys(&down),
        ["hint", "outcome", "path", "pod", "resources", "schema"]
    );
    assert_eq!(down["outcome"], "left");
    assert_eq!(down["resources"][0]["outcome"], "destroyed");
    let stuck = &down["resources"][1];
    assert_eq!(stuck["outcome"], "left");
    let error = stuck["error"].as_str().unwrap();
    assert!(error.contains("no-such-option"), "{error}");
    let hint = format!("fix the cause and run it again: {}", s.command("down"));
    assert_eq!(down["hint"], hint);
    assert!(
        stderr.ends_with(&format!("\nbranchpod: {hint}\n")),
        "{stderr}"
    );
}

#[test]
fn state_that_cannot_be_removed_is_left_without_a_resource_that_is() {
    let s = Setup::new(None);
    let data = json!({ "create": ["x"] });
    s.record(&[entry("command", "app", "intent", data)]);
    // In the way of the directory.
    fs::write(s.home().join("history"), "").unwrap();
    let (code, down, stderr) = s.json("down");
    assert_eq!((code, &down["outcome"]), (3, &json!("left")), "{stderr}");
    assert_eq!(down["resources"][0]["outcome"], "nothing_to_undo");
    assert!(down["state_error"].is_string(), "{down:#}");
    fs::remove_file(s.home().join("history")).unwrap();
    assert_eq!(s.json("down").1["outcome"], "clean");
}

/// `4` and `5` are in `status.rs`.
#[test]
fn exit_codes_are_the_same_with_and_without_json() {
    let s = Setup::new(None);
    let path = s.worktree.as_os_str();
    let both = |command: &str, path: &OsStr| {
        let text = s.run(&[command.as_ref(), path]).0;
        let json = s.run(&[command.as_ref(), "--json".as_ref(), path]).0;
        assert_eq!(text, json, "{command}");
        text
    };
    assert_eq!(both("down", path), 0);
    assert_eq!(both("status", path), 0);
    assert_eq!(both("up", path), 1);
    assert_eq!(both("config", path), 1);
    s.record(&[entry("service", "web", "intent", Value::Null)]);
    assert_eq!(both("down", path), 3);

    // The arguments are not understood, `--json` included.
    let (code, stdout, _) = s.run(&["up".as_ref(), "--json".as_ref(), "--nonsense".as_ref()]);
    assert_eq!((code, stdout.as_str()), (2, ""));

    let (code, help, _) = s.run(&["--help".as_ref()]);
    assert_eq!(code, 0);
    for code in 0..=6 {
        assert!(help.contains(&format!("\n  {code}  ")), "{help}");
    }
}

#[test]
fn run_log_links_both_ways_and_only_captures_stderr() {
    // These values come from files, not from argv (which the private run file does record).
    let create = script(
        "type secret & type notice 1>&2",
        "cat secret; cat notice >&2",
    );
    let fail = script(
        "type secret & type failure 1>&2 & exit 3",
        "cat secret; cat failure >&2; exit 3",
    );
    let s = Setup::new(Some(&format!(
        "[[command]]\nname = 'a'\ncreate = {create}\n[[command]]\nname = 'b'\ncreate = {fail}\n"
    )));
    fs::write(s.worktree.join("secret"), "private-output").unwrap();
    let notice = "private-notice\n".repeat(8192);
    fs::write(s.worktree.join("notice"), &notice).unwrap();
    let failure = "private-error\n".repeat(8192);
    fs::write(s.worktree.join("failure"), &failure).unwrap();
    let (code, up, _) = s.json("up");
    assert_eq!(code, 1);
    let pod = up["pod"]["id"].as_str().unwrap();
    let ledger = s.home().join("pods").join(pod).join("ledger.jsonl");
    let entries: Vec<Value> = fs::read_to_string(&ledger)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let id = entries[0]["run_id"].as_str().unwrap();
    assert_eq!(entries.len(), 4);
    assert!(entries.iter().all(|e| e["run_id"] == id));
    let log = s.home().join("runs").join(format!("{id}.jsonl"));
    let text = fs::read_to_string(&log).unwrap();
    assert!(!text.contains("private-output"), "{text}");
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["run_id"], id);
    assert_eq!(lines[1]["argv"], json!(["up", "--json", s.path()]));
    assert!(lines.iter().any(|row| row["pod"] == pod));
    let operations: Vec<_> = lines.iter().filter(|row| row["op"].is_string()).collect();
    assert_eq!(operations.len(), entries.len());
    for (line, entry) in operations.into_iter().zip(&entries) {
        for field in ["kind", "name", "op", "ts_ms"] {
            assert_eq!(line[field], entry[field]);
        }
        assert_eq!(line.as_object().unwrap().len(), 4);
    }
    let commands: Vec<_> = lines
        .iter()
        .filter(|row| row["fields"]["role"] == "command")
        .collect();
    assert_eq!(commands.len(), 4);
    assert_eq!(
        commands[0]["argv"],
        serde_json::from_str::<Value>(&create).unwrap()
    );
    assert_eq!(
        commands[1]["stderr"]
            .as_str()
            .unwrap()
            .replace("\r\n", "\n"),
        notice
    );
    assert_eq!(
        commands[2]["argv"],
        serde_json::from_str::<Value>(&fail).unwrap()
    );
    assert_eq!(
        commands[3]["stderr"]
            .as_str()
            .unwrap()
            .replace("\r\n", "\n"),
        failure
    );
    // Each breadcrumb is written only after the ledger has synced the outcome.
    // Large child stderr must not consume the last space before that happens.
    for (name, op, marker) in [
        ("a", "created", "private-notice"),
        ("b", "failed", "private-error"),
    ] {
        let synced = lines
            .iter()
            .position(|row| row["name"] == name && row["op"] == op)
            .unwrap();
        let logged = lines
            .iter()
            .position(|row| {
                row["stderr"]
                    .as_str()
                    .is_some_and(|s| s.starts_with(marker))
            })
            .unwrap();
        assert!(synced < logged);
    }
    assert!(commands[3]["elapsed_us"].is_number());
    assert!(lines.iter().any(|row| row["error"] == "incomplete"));
    assert_eq!(lines.last().unwrap()["exit"], 1);
    assert!(lines.last().unwrap()["elapsed_ms"].is_number());
    let status = || s.run(&["status".as_ref(), s.worktree.as_os_str()]).1;
    assert!(!s.json("status").1.to_string().contains(id));
    assert!(status().contains(log.to_str().unwrap()));
    // A parseable old ledger needs no migration, even when the new down appends to it.
    let mut old = String::new();
    for mut e in entries.clone() {
        e.as_object_mut().unwrap().remove("run_id");
        old.push_str(&format!("{e}\n"));
    }
    fs::write(ledger, old).unwrap();
    assert_eq!(s.json("down").1["outcome"], "clean");
    assert!(!status().contains("Last failed"));
}

#[test]
fn a_queued_down_that_finds_no_pod_preserves_the_incident() {
    let fail = script("exit 3", "exit 3");
    let s = Setup::new(Some(&format!(
        "[[command]]\nname = 'app'\ncreate = {fail}\n"
    )));
    let (code, up, _) = s.json("up");
    assert_eq!(code, 1);
    let pod = up["pod"]["id"].as_str().unwrap();
    let status = || s.run(&["status".as_ref(), s.worktree.as_os_str()]).1;
    let first = status();
    let incident = first
        .lines()
        .find(|line| line.starts_with("Last failed"))
        .unwrap();
    // A queued down has not superseded this failure. Wait for its lock notice, not a timer.
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let lock = fs::File::open(s.home().join("locks").join(format!("{pod}.lock"))).unwrap();
    lock.lock().unwrap();
    let trace = s.base.join("queued.json");
    let mut down = s
        .bp()
        .args(["down", "--json", "--trace"])
        .arg(&trace)
        .arg(&s.worktree)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut notice = String::new();
    BufReader::new(down.stderr.as_mut().unwrap())
        .read_line(&mut notice)
        .unwrap();
    assert!(notice.contains("waiting"), "{notice}");
    assert!(status().contains(incident));
    // Model the previous holder failing to remove the directory after removing pod.json.
    let dir = s.home().join("pods").join(pod);
    fs::remove_file(dir.join("ledger.jsonl")).unwrap();
    fs::remove_file(dir.join("pod.json")).unwrap();
    drop(lock);
    let output = down.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["outcome"], "no_pod");
    let spans: Vec<Value> = serde_json::from_slice(&fs::read(trace).unwrap()).unwrap();
    assert!(
        spans
            .iter()
            .any(|span| span["name"] == "lock_wait" && span["args"]["pod"] == pod)
    );
    assert!(status().contains(incident));
}

#[test]
fn unavailable_log_does_not_change_command_or_json() {
    let s = Setup::new(Some(""));
    fs::create_dir(s.home()).unwrap();
    fs::write(s.home().join("runs"), "not ours").unwrap();
    assert_eq!(s.json("up").0, 0);
    assert_eq!(s.json("down").0, 0);
    assert_eq!(
        fs::read_to_string(s.home().join("runs")).unwrap(),
        "not ours"
    );
}

#[test]
fn parallel_invocations_have_separate_run_files() {
    let s = Setup::new(None);
    let children: Vec<_> = (0..6)
        .map(|_| {
            s.bp()
                .args(["up", "--json"])
                .arg(&s.worktree)
                .env("SECRET", "private-value")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doc["error"]["code"], "no_config");
    }
    let mut count = 0;
    for path in fs::read_dir(s.home().join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
    {
        if path.extension() != Some(OsStr::new("jsonl")) {
            continue;
        }
        count += 1;
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("private-value"));
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            rows[0]["run_id"],
            path.file_stem().unwrap().to_str().unwrap()
        );
        assert!(rows.iter().any(|row| row["error"] == "no_config"));
        assert_eq!(rows.last().unwrap()["exit"], 1);
    }
    assert_eq!(count, 6);
}

#[test]
fn status_does_not_advertise_a_run_it_rotates_away() {
    let fail = script("exit 3", "exit 3");
    let s = Setup::new(Some(&format!(
        "[[command]]\nname = 'app'\ncreate = {fail}\n"
    )));
    assert_eq!(s.json("up").0, 1);
    let status = || s.run(&["status".as_ref(), s.worktree.as_os_str()]).1;
    let first = status();
    let log = Path::new(
        first
            .lines()
            .find_map(|line| line.strip_prefix("Last failed up/down: "))
            .unwrap(),
    );
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86400);
    for path in [log, &s.home().join("runs/rotate.lock")] {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let after = status();
    assert!(!log.exists());
    assert!(!after.contains("Last failed"), "{after}");
}

#[test]
fn usage_and_refused_up_log_the_same_pod_without_a_ledger() {
    let s = Setup::new(Some(PORT));
    fs::write(
        s.worktree.join("branchpod.local.toml"),
        "min_free_memory='1000000000 GiB'",
    )
    .unwrap();
    assert_eq!(s.json("usage").0, 0);
    let (code, doc, _) = s.json("up");
    assert_eq!(code, 6);
    let mut commands = Vec::new();
    for item in fs::read_dir(s.home().join("runs")).unwrap() {
        let path = item.unwrap().path();
        if path.extension() != Some(OsStr::new("jsonl")) {
            continue;
        }
        let rows: Vec<Value> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(rows.iter().any(|row| row["pod"] == doc["pod"]["id"]));
        let command = rows[1]["argv"][0].as_str().unwrap();
        if command == "up" {
            assert!(rows.iter().any(|row| row["error"] == "limit_reached"));
            assert_eq!(rows.last().unwrap()["exit"], 6);
        } else {
            assert_eq!(rows.last().unwrap()["exit"], 0);
        }
        commands.push(command.to_owned());
    }
    commands.sort();
    assert_eq!(commands, ["up", "usage"]);
}

#[test]
fn two_projects_compete_for_one_slot() {
    let a = Setup::new(Some(PORT));
    let b = Setup::new(Some(PORT));
    let start = |project: &Setup| {
        a.bp()
            .args(["up", "--json"])
            .arg(&project.worktree)
            .env("BP_MAX_PODS", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let children = [start(&a), start(&b)];
    let mut results = children.map(|child| child.wait_with_output().unwrap());
    results.sort_by_key(|out| out.status.code());
    let [winner, loser] = results;
    assert!(winner.status.success(), "{winner:?}");
    assert_eq!(loser.status.code(), Some(6), "{loser:?}");
    let up: Value = serde_json::from_slice(&winner.stdout).unwrap();
    let blocked: Value = serde_json::from_slice(&loser.stdout).unwrap();
    let id = up["pod"]["id"].as_str().unwrap();
    assert_eq!(blocked["error"]["code"], "limit_reached");
    assert!(
        blocked["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("branchpod down <path>")
    );
    assert_eq!(blocked["resources"], json!([]));
    assert_eq!(
        blocked["admission"],
        json!({"limit":"max_pods", "threshold":1, "actual":1, "pods":{(id):up["pod"]["worktree"]}})
    );
    assert!(
        !a.home()
            .join("pods")
            .join(blocked["pod"]["id"].as_str().unwrap())
            .exists()
    );
    let path = Path::new(up["pod"]["worktree"].as_str().unwrap());
    assert_eq!(a.json_of("down", path).0, 0);
}

#[test]
fn admission_counts_older_commands_and_leftovers_but_never_refuses_resume() {
    let create = script("echo ok", "echo ok");
    let destroy = script("if not exist ready exit /b 1", "test -f ready");
    let s = Setup::new(Some(&format!(
        "[[command]]\nname='app'\ncreate={create}\ndestroy={destroy}"
    )));
    let (code, up, stderr) = s.json("up");
    assert_eq!(code, 0, "{stderr}");
    let id = up["pod"]["id"].as_str().unwrap();
    // The unlimited pod counts even without a reservation, as one made by an older version would.
    assert_eq!(s.json("usage").1["usage"]["pods"][id], json!(s.worktree));
    let local = s.worktree.join("branchpod.local.toml");
    fs::write(&local, "max_pods=1\nmin_free_memory='1000000000 GiB'").unwrap();
    let (code, doc, stderr) = s.json("usage");
    assert_eq!(code, 0, "{stderr}");
    let usage = &doc["usage"];
    assert_eq!(usage["max_pods"], 1);
    assert_eq!(usage["pods"][id], json!(s.worktree));
    assert_eq!(usage["reason"], "max_pods");
    let (code, text, _) = s.run(&["usage".as_ref(), s.worktree.as_os_str()]);
    assert_eq!(code, 0);
    assert!(text.starts_with("pods: 1 (max_pods: 1)\navailable memory: "));
    assert!(text.ends_with("can_up: no (max_pods)\n"));
    assert_eq!(text.lines().count(), 3);
    assert_eq!(usage["can_up"], false);
    assert_eq!(usage["min_free_memory"], 1_000_000_000_u64 << 30);
    assert!(usage["available_memory"].is_u64());
    assert_eq!(s.json("up").1["outcome"], "already_up");
    assert_eq!(s.json("down").0, 3);
    assert_eq!(s.json("usage").1["usage"]["reason"], "max_pods");
    fs::write(s.worktree.join("ready"), "").unwrap();
    assert_eq!(s.json("down").0, 0);
    let (code, doc, stderr) = s.json("up");
    assert_eq!(code, 6, "{stderr}");
    assert_eq!(doc["admission"]["limit"], "min_free_memory");
    assert_eq!(doc["admission"]["pods"], json!({}));
    let out = s
        .bp()
        .args(["usage", "--json"])
        .arg(&s.worktree)
        .env("BP_MAX_PODS", "2")
        .env("BP_MIN_FREE_MEMORY", "0MiB")
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["usage"]["max_pods"], 2);
    assert_eq!(doc["usage"]["can_up"], true);
}

#[test]
fn limits_are_local_and_must_be_valid() {
    let s = Setup::new(None);
    s.configure(PORT);
    let out = s
        .bp()
        .args(["up", "--json"])
        .arg(&s.worktree)
        .env("BP_MIN_FREE_MEMORY", "2 GB")
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"]["code"], "config_invalid");
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("BP_MIN_FREE_MEMORY")
    );
    for key in ["max_pods=1", "min_free_memory='2 GiB'"] {
        s.configure(key);
        assert_eq!(s.json("up").1["error"]["code"], "config_invalid");
    }
    s.configure(PORT);
    for key in [
        "max_pods=-1",
        "min_free_memory='2 GB'",
        "min_free_memory='18446744073709551615 MiB'",
    ] {
        fs::write(s.worktree.join("branchpod.local.toml"), key).unwrap();
        assert_eq!(s.json("usage").1["error"]["code"], "config_invalid");
    }
}

#[test]
fn a_torn_destroy_or_bad_ledger_cannot_give_away_a_slot() {
    let a = Setup::new(Some(PORT));
    let b = Setup::new(Some(PORT));
    fs::write(b.worktree.join("branchpod.local.toml"), "max_pods=1").unwrap();
    let (code, up, stderr) = a.json("up");
    assert_eq!(code, 0, "{stderr}");
    let ledger = a
        .home()
        .join("pods")
        .join(up["pod"]["id"].as_str().unwrap())
        .join("ledger.jsonl");
    let original = fs::read_to_string(&ledger).unwrap();
    fs::write(&ledger, format!("{original}{{\"v\":1,\"op\":\"destroy")).unwrap();
    assert_eq!(a.json_of("up", &b.worktree).0, 6);
    let mut torn = original.as_bytes().to_vec();
    torn.extend_from_slice(b"{\"name\":\"caf\xc3");
    fs::write(&ledger, torn).unwrap();
    assert_eq!(
        a.json_of("usage", &b.worktree).1["usage"]["reason"],
        "max_pods"
    );
    assert_eq!(a.json_of("up", &b.worktree).0, 6);
    fs::write(&ledger, "broken\n").unwrap();
    assert_eq!(a.json_of("up", &b.worktree).0, 1);
    fs::write(
        b.worktree.join("branchpod.local.toml"),
        "max_pods=1\nmin_free_memory='1000000000 GiB'",
    )
    .unwrap();
    let (code, doc, stderr) = a.json_of("up", &b.worktree);
    assert_eq!(code, 6, "{stderr}");
    assert_eq!(doc["error"]["code"], "limit_reached");
    assert_eq!(doc["admission"]["limit"], "min_free_memory");
    assert_eq!(doc["admission"]["pods"], Value::Null);
    assert!(doc["admission"]["pods_error"].is_string());
    assert!(stderr.contains("pod list unavailable"));
    // No count limit: do not scan a different project's corrupt ledger.
    fs::write(b.worktree.join("branchpod.local.toml"), "").unwrap();
    assert_eq!(a.json_of("up", &b.worktree).0, 0);
    fs::write(ledger, original).unwrap();
    assert_eq!(a.json_of("down", &b.worktree).0, 0);
    assert_eq!(a.json("down").0, 0);
}

#[test]
fn verbose_and_timeline_share_spans_without_exporting_argv_or_stderr() {
    let create = script("echo sensitive 1>&2", "echo sensitive >&2");
    let s = Setup::new(Some(&format!(
        "[[command]]\nname = 'app'\ncreate = {create}\n"
    )));
    let path = s.base.join("timeline é.json");
    let out = s
        .bp()
        .env("BP_LOG", "off")
        .args(["-v", "up", "--json", "--trace"])
        .arg(&path)
        .arg(&s.worktree)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["outcome"], "created");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("INFO create") && stderr.contains("DEBUG preflight"),
        "{stderr}"
    );
    let trace = fs::read_to_string(&path).unwrap();
    assert!(!trace.contains("sensitive") && !stderr.contains("sensitive"));
    let spans: Vec<Value> = serde_json::from_str(&trace).unwrap();
    for name in ["lock", "create", "child", "up"] {
        assert!(
            spans.iter().any(|row| row["name"] == name
                && row["ph"] == "X"
                && row["dur"].is_number()
                && row["ts"].is_number()),
            "{trace}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    // Existing files, including links, must not be opened even to append.
    let status = |level: &str, path: &Path| {
        let out = s
            .bp()
            .env("BP_LOG", level)
            .arg("--trace")
            .arg(path)
            .args(["status", "--json"])
            .arg(&s.worktree)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let _: Value = serde_json::from_slice(&out.stdout).unwrap();
        let text = String::from_utf8(out.stderr).unwrap();
        assert!(text.contains("cannot create trace"), "{text}");
        text
    };
    assert!(status("info", &path).contains("INFO status"));
    assert!(!status("warn", &path).contains("INFO status"));
    assert_eq!(fs::read_to_string(&path).unwrap(), trace);
    #[cfg(unix)]
    {
        let link = s.base.join("trace.link");
        let target = s.base.join("missing");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        status("trace", &link);
        assert!(!target.exists());
    }
    assert_eq!(s.json("down").0, 0);
}
