//! Plugins on `PATH`: what they are told by `up`, `down` and `gc`, and that nothing they do matters to those.

mod common;

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const PATIENCE: Duration = Duration::from_secs(30);

struct Home {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    /// Where the plugins are. Not ASCII, and with a space: that is the normal case.
    bin: PathBuf,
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
        let bin = base.join("my pl\u{fc}gins");
        fs::create_dir(&bin).unwrap();
        Home {
            base,
            bin,
            _tmp: tmp,
        }
    }

    /// A main checkout: both config files are read from it.
    fn worktree(&self, name: &str, config: &str, plugins: &str) -> PathBuf {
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
        enable(&worktree, plugins);
        worktree
    }

    /// A plugin in `bin` that keeps what it reads and then goes on with a script.
    fn plugin(&self, name: &str, windows: &str, unix: &str) {
        script(
            &self.bin,
            name,
            &format!("findstr \"^\" >> \"%~dp0{name}.got\"\r\n{windows}"),
            &format!("cat >> \"${{0%/*}}/{name}.got\"\n{unix}"),
        );
    }

    /// What the plugin was told so far.
    fn got(&self, name: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.bin.join(format!("{name}.got")));
        let lines = text.unwrap_or_default();
        let lines = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap());
        lines.collect()
    }

    fn events(&self, name: &str) -> Vec<String> {
        let events = self.got(name).into_iter();
        events
            .map(|e| e["event"].as_str().unwrap().to_owned())
            .collect()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut dirs = vec![self.bin.clone()];
        dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut bp = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        bp.args(args)
            .env_remove("BP_LOG")
            .env_remove("BP_MAX_PODS")
            .env_remove("BP_MIN_FREE_MEMORY")
            .env("BRANCHPOD_HOME", self.base.join("home"))
            .env("PATH", std::env::join_paths(dirs).unwrap());
        bp
    }

    fn bp(&self, args: &[&str]) -> Output {
        self.output(&mut self.command(args))
    }

    /// Its output goes to files: a supervisor that held a pipe would keep us waiting.
    fn output(&self, bp: &mut Command) -> Output {
        let log = |name: &str| self.base.join(name);
        let (stdout, stderr) = (log("stdout"), log("stderr"));
        let status = bp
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

    /// Runs `up` or `down` with `--json`; its document and its stderr.
    fn run(&self, command: &str, worktree: &Path, code: i32) -> (Value, String) {
        let out = self.bp(&[command, "--json", worktree.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        // One document and nothing else.
        let document = serde_json::from_slice(&out.stdout).unwrap();
        (document, String::from_utf8(out.stderr).unwrap())
    }
}

fn enable(worktree: &Path, plugins: &str) {
    fs::write(worktree.join("branchpod.local.toml"), plugins).unwrap();
}

/// The recorded process of a resource.
#[cfg(unix)]
fn pid(home: &Home, worktree: &Path, name: &str) -> libc::pid_t {
    let out = home.bp(&["status", "--json", worktree.to_str().unwrap()]);
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    let resources = status["resources"].as_array().unwrap();
    let found = resources.iter().find(|r| r["name"] == name);
    let pid = found.unwrap()["data"]["process"]["pid"].as_i64().unwrap();
    pid.try_into().unwrap()
}

#[cfg(unix)]
fn signal(pid: libc::pid_t, signal: libc::c_int) {
    assert!(pid > 1);
    // SAFETY: plain system call for a process that the test has started.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

/// What `command` does with a signal from its start, whatever we were started with.
#[cfg(unix)]
fn disposition(command: &mut Command, signal: libc::c_int, action: libc::sighandler_t) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `signal` is async-signal-safe, as `pre_exec` requires.
    unsafe {
        command.pre_exec(move || {
            libc::signal(signal, action);
            Ok(())
        });
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `bp-<name>` in `dir`.
fn script(dir: &Path, name: &str, windows: &str, unix: &str) -> PathBuf {
    let (file, text) = if cfg!(windows) {
        (
            format!("bp-{name}.cmd"),
            format!("@echo off\r\n{windows}\r\n"),
        )
    } else {
        (format!("bp-{name}"), format!("#!/bin/sh\n{unix}\n"))
    };
    let file = dir.join(file);
    fs::write(&file, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    file
}

/// The service `web`, which writes nothing.
fn service() -> String {
    let run = if cfg!(windows) {
        vec!["cmd", "/d", "/c", "ping -n 300 127.0.0.1 > nul"]
    } else {
        vec!["sh", "-c", "exec sleep 300"]
    };
    format!("[[service]]\nname = \"web\"\nrun = {}\n", json!(run))
}

const PORT: &str = "[port.web]\nrange = [41000, 41999]\n";
const LOG: &str = "[plugin.log]\ntimeout_seconds = 60\n";

/// A document as it is but for the time it was written.
fn timeless(mut document: Value) -> Value {
    let ts = document.as_object_mut().unwrap().remove("ts_ms").unwrap();
    assert!(ts.as_u64().unwrap() > 1_700_000_000_000);
    document
}

#[test]
fn a_plugin_is_told_what_the_stream_tells() {
    let home = Home::new();
    home.plugin("log", "", "");
    let worktree = home.worktree("wt-\u{e9}", &service(), LOG);

    let mut watcher = home
        .command(&["events", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, lines) = channel();
    let out = BufReader::new(watcher.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in out.lines() {
            let line: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if line["event"] != "heartbeat" && send.send(line).is_err() {
                break;
            }
        }
    });
    let next = || timeless(lines.recv_timeout(PATIENCE).unwrap());
    assert_eq!(next()["event"], "snapshot");

    let (_, stderr) = home.run("up", &worktree, 0);
    assert!(!stderr.contains("plugin"), "{stderr}");
    let mut stream = vec![next(), next()];
    // Nothing happens.
    home.run("up", &worktree, 0);
    home.run("down", &worktree, 0);
    stream.extend([next(), next()]);
    let _ = watcher.kill();
    let _ = watcher.wait();

    let got: Vec<Value> = home.got("log").into_iter().map(timeless).collect();
    assert_eq!(got, stream);
    let events = ["service.started", "pod.up", "service.exited", "pod.down"];
    assert_eq!(home.events("log"), events);
    assert_eq!(got[2]["service"]["state"], "stopped");
}

#[test]
fn only_what_is_enabled_is_run_and_it_can_change_in_a_live_pod() {
    let home = Home::new();
    home.plugin("log", "", "");
    let worktree = home.worktree("wt", PORT, "");
    let (up, _) = home.run("up", &worktree, 0);
    let id = up["pod"]["id"].as_str().unwrap();
    let recorded = home.base.join("home/pods").join(id).join("pod.json");
    assert!(!fs::read_to_string(&recorded).unwrap().contains("plugin"));
    home.run("down", &worktree, 0);
    home.run("up", &worktree, 0);
    assert_eq!(home.got("log"), Vec::<Value>::new());

    // Not a change of the config that would take `down` first.
    enable(&worktree, LOG);
    let (up, _) = home.run("up", &worktree, 0);
    assert_eq!(up["outcome"], "already_up");
    // `down` does not read the config: it may be gone, or another one.
    enable(&worktree, "nonsense");
    home.run("down", &worktree, 0);
    assert_eq!(home.events("log"), ["pod.down"]);

    // The project cannot enable one.
    enable(&worktree, "");
    let project = format!("version = 1\n{PORT}{LOG}");
    fs::write(worktree.join("branchpod.toml"), project).unwrap();
    let (up, _) = home.run("up", &worktree, 1);
    assert_eq!(up["error"]["code"], "config_invalid");
    assert_eq!(home.events("log"), ["pod.down"]);
}

/// Whatever is wrong with a plugin, `up` and `down` do their work, say so and end in time.
#[test]
fn a_bad_plugin_changes_nothing_but_a_warning() {
    let home = Home::new();
    let plugins = [
        ("missing", "was not run: there is no bp-missing on PATH"),
        ("fails", "failed (exit "),
        ("hangs", "was stopped after 2 s"),
        ("deaf", "was stopped after 2 s"),
        ("closes", ""),
        ("shouts", ""),
        ("leaves", ""),
        ("good", ""),
        #[cfg(unix)]
        ("unusable", "is not executable"),
    ];
    home.plugin(
        "fails",
        "echo why 1>&2\r\nexit /b 3",
        "echo why >&2\nexit 3",
    );
    home.plugin("hangs", "ping -n 300 127.0.0.1 > nul", "sleep 300");
    script(
        &home.bin,
        "deaf",
        "ping -n 300 127.0.0.1 > nul",
        "sleep 300",
    );
    script(&home.bin, "closes", "exit /b 0", "exec <&-\nexit 0");
    // On both streams: neither may reach the document of `--json`, nor fill up and block.
    home.plugin(
        "shouts",
        "for /L %%i in (1,1,3000) do @(echo {\"shouted\":\"a long line of output\"}& echo a long line of output 1>&2)",
        "i=0; while [ $i -lt 9000 ]; do echo '{\"shouted\":\"output\"}'; echo 'a long line' >&2; i=$((i+1)); done",
    );
    // It writes for as long as it lives.
    home.plugin(
        "leaves",
        "if exist \"%~dp0alive\" del \"%~dp0alive\"\r\n\
         start /b cmd /d /c \"for /L %%i in (1,1,300) do @(echo x>> \"%~dp0alive\"& ping -n 2 127.0.0.1 > nul)\"\r\n\
         :wait\r\n\
         if exist \"%~dp0alive\" exit /b 0\r\n\
         ping -n 2 127.0.0.1 > nul\r\n\
         goto wait",
        "rm -f \"${0%/*}/alive\"\n\
         (while :; do echo x >> \"${0%/*}/alive\"; sleep 0.2; done) &\n\
         while ! [ -e \"${0%/*}/alive\" ]; do sleep 0.05; done",
    );
    home.plugin("good", "", "");
    fs::write(home.bin.join("bp-unusable"), "").unwrap();

    let enabled: String = plugins
        .iter()
        .map(|(name, _)| match *name {
            "hangs" | "deaf" => format!("[plugin.{name}]\ntimeout_seconds = 2\n"),
            _ => format!("[plugin.{name}]\ntimeout_seconds = 60\n"),
        })
        .collect();
    let worktree = home.worktree("wt", PORT, &enabled);
    for (command, outcome) in [("up", "created"), ("down", "clean")] {
        let (document, stderr) = home.run(command, &worktree, 0);
        assert_eq!(document["outcome"], outcome, "{document:#}");
        assert_eq!(document["resources"][0]["name"], "web");
        for (name, problem) in plugins {
            let warnings: Vec<&str> = stderr
                .lines()
                .filter(|line| line.starts_with(&format!("branchpod: warning: plugin {name} ")))
                .collect();
            if problem.is_empty() {
                assert_eq!(warnings, Vec::<&str>::new(), "{stderr}");
            } else {
                assert_eq!(warnings.len(), 1, "{name}: {stderr}");
                assert!(warnings[0].contains(problem), "{}", warnings[0]);
            }
        }
        assert!(stderr.contains("\n  why"), "{stderr}");
        assert!(!stderr.contains("shouted"), "{stderr}");
    }
    assert_eq!(home.events("good"), ["pod.up", "pod.down"]);

    // Nothing that a plugin has started outlives it. It did start.
    let alive = || fs::metadata(home.bin.join("alive")).unwrap().len();
    let before = alive();
    assert!(before > 0);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(alive(), before);

    // What went wrong can be found without the stderr of a hook.
    let runs = fs::read_dir(home.base.join("home/runs")).unwrap();
    let runs: String = runs
        .map(|run| fs::read_to_string(run.unwrap().path()).unwrap())
        .collect();
    assert!(runs.contains("there is no bp-missing on PATH"), "{runs}");
    assert!(runs.contains("\"stderr\":\"why"), "{runs}");
}

#[test]
fn several_hanging_plugins_take_no_longer_than_one() {
    let home = Home::new();
    let mut enabled = String::new();
    for name in ["a", "b", "c", "d", "e", "f"] {
        script(&home.bin, name, "ping -n 300 127.0.0.1 > nul", "sleep 300");
        enabled.push_str(&format!("[plugin.{name}]\ntimeout_seconds = 5\n"));
    }
    let worktree = home.worktree("wt", PORT, &enabled);
    let started = Instant::now();
    let (_, stderr) = home.run("up", &worktree, 0);
    let took = started.elapsed();
    assert_eq!(stderr.matches("was stopped after 5 s").count(), 6);
    // One after the other they would take 30 seconds.
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_secs(20),
        "{took:?}"
    );
    enable(&worktree, "");
    home.run("up", &worktree, 0);
}

/// The lock is free by then. A plugin is not told what it does itself, or it would never end.
#[test]
fn a_plugin_may_ask_about_the_pod_and_take_it_down() {
    let home = Home::new();
    let bp = env!("CARGO_BIN_EXE_branchpod");
    let worktree = home.base.join("wt");
    let at = worktree.to_str().unwrap();
    home.plugin(
        "nested",
        &format!(
            "\"{bp}\" status --json \"{at}\" > \"%~dp0status\"\r\n\"{bp}\" down \"{at}\" > \"%~dp0down\" 2>&1"
        ),
        &format!(
            "'{bp}' status --json '{at}' > \"${{0%/*}}/status\"\n'{bp}' down '{at}' > \"${{0%/*}}/down\" 2>&1"
        ),
    );
    home.plugin("log", "", "");
    let plugins = format!("{LOG}[plugin.nested]\ntimeout_seconds = 60\n");
    assert_eq!(home.worktree("wt", &service(), &plugins), worktree);

    let (up, stderr) = home.run("up", &worktree, 0);
    assert_eq!(up["outcome"], "created");
    assert!(!stderr.contains("plugin"), "{stderr}");
    let status = fs::read(home.bin.join("status")).unwrap();
    let status: Value = serde_json::from_slice(&status).unwrap();
    // The same home, and nobody at work on it.
    assert_eq!(status["pod"]["id"], up["pod"]["id"]);
    assert_eq!(status["health"]["state"], "healthy", "{status:#}");
    let down = fs::read_to_string(home.bin.join("down")).unwrap();
    assert!(down.contains("clean"), "{down}");

    let up = ["service.started", "pod.up"];
    assert_eq!(home.events("nested"), up);
    let mut all = home.events("log");
    all.sort();
    assert_eq!(
        all,
        ["pod.down", "pod.up", "service.exited", "service.started"]
    );
    assert_eq!(home.run("down", &worktree, 0).0["outcome"], "no_pod");
}

#[test]
fn a_plugin_runs_in_the_home_without_arguments() {
    let home = Home::new();
    home.plugin(
        "log",
        "(cd\r\necho %BRANCHPOD_HOME%\r\necho [%*]\r\necho [%GIT_DIR%]) > \"%~dp0context\"",
        "(pwd -P; echo \"$BRANCHPOD_HOME\"; echo \"[$*]\"; echo \"[$GIT_DIR]\") > \"${0%/*}/context\"",
    );
    let worktree = home.worktree("wt", PORT, LOG);
    let check = |command: &mut Command| {
        let out = home.output(command);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let context = fs::read_to_string(home.bin.join("context")).unwrap();
        fs::remove_file(home.bin.join("context")).unwrap();
        let lines: Vec<&str> = context.lines().map(str::trim).collect();
        let expected = home.base.join("home");
        let expected = expected.to_str().unwrap();
        assert_eq!(lines, [expected, expected, "[]", "[]"]);
    };
    // A relative home means something else in another directory.
    let mut up = home.command(&["up", "wt"]);
    check(up.current_dir(&home.base).env("BRANCHPOD_HOME", "home"));
    // As in a git hook.
    let mut down = home.command(&["down", worktree.to_str().unwrap()]);
    check(
        down.current_dir(&worktree)
            .env("GIT_DIR", worktree.join(".git")),
    );
}

/// `npm run` and the like put directories of the project on `PATH`.
#[test]
fn a_plugin_of_the_worktree_or_the_current_directory_is_not_run() {
    let home = Home::new();
    let worktree = home.worktree("wt", PORT, LOG);
    let bin = worktree.join("node_modules").join(".bin");
    fs::create_dir_all(&bin).unwrap();
    let elsewhere = home.base.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    for dir in [&bin, &elsewhere] {
        script(
            dir,
            "log",
            "echo x > \"%~dp0ran\"",
            "echo x > \"${0%/*}/ran\"",
        );
    }
    let up = |dirs: &[&Path]| {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = dirs.iter().map(|dir| dir.to_path_buf());
        let path: OsString =
            std::env::join_paths(dirs.chain(std::env::split_paths(&path))).unwrap();
        let mut up = home.command(&["up", worktree.to_str().unwrap()]);
        up.env("PATH", path).current_dir(&elsewhere);
        let out = home.output(&mut up);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(!bin.join("ran").exists() && !elsewhere.join("ran").exists());
        home.run("down", &worktree, 0);
        String::from_utf8(out.stderr).unwrap()
    };
    let stderr = up(&[Path::new(""), Path::new(".")]);
    assert!(stderr.contains("no bp-log on PATH"), "{stderr}");
    let stderr = up(&[&bin]);
    assert!(stderr.contains("belongs to a worktree"), "{stderr}");
    // One that is meant comes after it.
    home.plugin("log", "", "");
    let stderr = up(&[&bin, &home.bin]);
    assert!(!stderr.contains("plugin"), "{stderr}");
    assert_eq!(home.events("log")[0], "pod.up");
}

/// `npm run` in one worktree can bring up or clean another one, of this project or not.
#[test]
fn a_plugin_of_a_worktree_nearby_is_not_run() {
    let home = Home::new();
    home.plugin("log", "", "");
    let main = home.worktree("main", PORT, LOG);
    let other = home.worktree("other", PORT, LOG);
    let git = |args: &[&str]| {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let mut git = Command::new("git");
        let git = git.arg("-C").arg(&main).args(identity).args(args);
        assert!(git.output().unwrap().status.success());
    };
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let linked = |name: &str| {
        let root = home.base.join(name);
        git(&["worktree", "add", "-q", "-b", name, root.to_str().unwrap()]);
        fs::write(root.join("branchpod.toml"), format!("version = 1\n{PORT}")).unwrap();
        root
    };
    let (a, b) = (linked("a"), linked("b"));
    let elsewhere = home.base.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let bin = |worktree: &Path| {
        let bin = worktree.join("node_modules").join(".bin");
        fs::create_dir_all(&bin).unwrap();
        script(
            &bin,
            "log",
            "echo x > \"%~dp0ran\"",
            "echo x > \"${0%/*}/ran\"",
        );
        bin
    };
    let (main_bin, a_bin) = (bin(&main), bin(&a));
    // `args` in `cwd`, with one of them before that of the user.
    let run = |cwd: &Path, bin: &Path, args: &[&str]| {
        let before = home.got("log").len();
        let path = std::env::var_os("PATH").unwrap();
        let dirs = [bin.to_path_buf(), home.bin.clone()].into_iter();
        let path = std::env::join_paths(dirs.chain(std::env::split_paths(&path))).unwrap();
        let mut command = home.command(args);
        let out = home.output(command.env("PATH", path).current_dir(cwd));
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(!bin.join("ran").exists(), "{args:?}");
        let told = home.events("log")[before..].to_vec();
        assert_eq!(told.len(), 1, "{args:?}: {told:?}");
        told[0].clone()
    };
    let up = |worktree: &Path, cwd: &Path, bin: &Path| {
        let told = run(cwd, bin, &["up", worktree.to_str().unwrap()]);
        assert_eq!(told, "pod.up");
    };
    // The main checkout of the pod.
    up(&a, &elsewhere, &main_bin);
    // Another worktree, that we are called from, and its main checkout.
    up(&b, &a.join("node_modules"), &a_bin);
    up(&other, &a, &main_bin);
    fs::rename(&b, home.base.join("moved")).unwrap();
    fs::remove_dir_all(home.base.join("moved")).unwrap();
    assert_eq!(run(&a, &a_bin, &["gc"]), "gc.cleaned");
}

/// A plugin may have run the `up` that starts a service. What that one does later is not its work.
#[test]
fn a_service_does_not_run_under_a_plugin() {
    let home = Home::new();
    let run = if cfg!(windows) {
        let script = "echo [%BRANCHPOD_PLUGIN%]> chain& ping -n 300 127.0.0.1 > nul";
        vec!["cmd", "/d", "/c", script]
    } else {
        let script = "echo \"[$BRANCHPOD_PLUGIN]\" > chain; exec sleep 300";
        vec!["sh", "-c", script]
    };
    let config = format!("[[service]]\nname = \"web\"\nrun = {}\n", json!(run));
    let worktree = home.worktree("wt", &config, "");
    let mut up = home.command(&["up", worktree.to_str().unwrap()]);
    let out = home.output(up.env("BRANCHPOD_PLUGIN", "above"));
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let chain = || fs::read_to_string(worktree.join("chain")).unwrap_or_default();
    until("the service has not started", || chain().ends_with('\n'));
    assert!(!chain().contains("above"), "{}", chain());
}

/// Ctrl+C reaches us alone: a plugin has a process group of its own.
#[cfg(unix)]
#[test]
fn nothing_of_a_plugin_survives_an_interrupted_command() {
    use std::os::unix::process::ExitStatusExt;
    let home = Home::new();
    let worktree = home.worktree("wt", PORT, LOG);
    let recorded = home.bin.join("pid");
    let slow = "sleep 300 & echo $! > \"${0%/*}/new\"; mv \"${0%/*}/new\" \"${0%/*}/pid\"; wait";
    // The last one ignores SIGHUP, as with `nohup`.
    for (sent, ignored) in [
        (libc::SIGINT, false),
        (libc::SIGTERM, false),
        (libc::SIGHUP, false),
        (libc::SIGHUP, true),
    ] {
        home.plugin("log", "", slow);
        let document = home.base.join("document");
        let mut up = home.command(&["up", "--json", worktree.to_str().unwrap()]);
        let action = if ignored {
            libc::SIG_IGN
        } else {
            libc::SIG_DFL
        };
        disposition(&mut up, sent, action);
        let mut up = up
            .stdout(fs::File::create(&document).unwrap())
            .spawn()
            .unwrap();
        until("the plugin has not started", || recorded.exists());
        let sleeper = fs::read_to_string(&recorded).unwrap();
        let sleeper: libc::pid_t = sleeper.trim().parse().unwrap();
        fs::remove_file(&recorded).unwrap();
        let bp = libc::pid_t::try_from(up.id()).unwrap();
        signal(bp, sent);
        let mut expected = sent;
        if ignored {
            std::thread::sleep(Duration::from_millis(500));
            assert!(up.try_wait().unwrap().is_none());
            expected = libc::SIGTERM;
            signal(bp, expected);
        }
        let started = Instant::now();
        assert_eq!(up.wait().unwrap().signal(), Some(expected));
        assert!(started.elapsed() < Duration::from_secs(20));
        // SAFETY: only asks whether there is such a process.
        until("a process of the plugin is left", || {
            (unsafe { libc::kill(sleeper, 0) }) != 0
        });
        // The command itself was done.
        let document: Value = serde_json::from_slice(&fs::read(document).unwrap()).unwrap();
        assert_eq!(document["outcome"], "created");
        home.plugin("log", "", "");
        home.run("down", &worktree, 0);
    }
}

/// Whoever ignores SIGCHLD passes that on to us, and the system would reap the plugin.
#[cfg(unix)]
#[test]
fn a_caller_that_ignores_its_children_does_not_make_a_plugin_fail() {
    let home = Home::new();
    home.plugin("log", "", "sleep 0.2");
    let worktree = home.worktree("wt", PORT, LOG);
    home.run("up", &worktree, 0);
    fs::rename(&worktree, home.base.join("moved")).unwrap();
    fs::remove_dir_all(home.base.join("moved")).unwrap();
    let mut gc = home.command(&["gc"]);
    disposition(&mut gc, libc::SIGCHLD, libc::SIG_IGN);
    let out = home.output(gc.current_dir(&home.base));
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stderr.contains("plugin"), "{stderr}");
    assert_eq!(home.events("log"), ["pod.up", "gc.cleaned"]);
}

/// `gc` asks no supervisor, and looking for what to tell plugins does not change that.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_supervisor_that_hangs_does_not_hold_up_gc() {
    let home = Home::new();
    home.plugin("log", "", "");
    let worktree = home.worktree("wt", &service(), LOG);
    home.run("up", &worktree, 0);
    let supervisor = pid(&home, &worktree, "supervisor");
    let web = pid(&home, &worktree, "web");
    signal(supervisor, libc::SIGSTOP);
    signal(web, libc::SIGKILL);
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    let out = home.bp(&["gc"]);
    let took = started.elapsed();
    signal(supervisor, libc::SIGCONT);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    // It would have 3 seconds to answer.
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(home.events("log"), ["service.started", "pod.up"]);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn gc_tells_of_an_orphaned_service() {
    let home = Home::new();
    home.plugin("log", "", "");
    // On Linux a service dies with its supervisor unless it does not want to.
    let run = if cfg!(target_os = "linux") {
        vec!["setpriv", "--pdeathsig", "clear", "sleep", "300"]
    } else {
        vec!["sleep", "300"]
    };
    let config = format!("[[service]]\nname = \"web\"\nrun = {}\n", json!(run));
    let worktree = home.worktree("wt", &config, LOG);
    home.run("up", &worktree, 0);
    let web = pid(&home, &worktree, "web");
    if cfg!(target_os = "linux") {
        // `setpriv` has done its work once it is `sleep`.
        until("the service has not started", || {
            fs::read_to_string(format!("/proc/{web}/comm")).is_ok_and(|name| name == "sleep\n")
        });
    }
    signal(pid(&home, &worktree, "supervisor"), libc::SIGKILL);
    until("gc has found nothing", || {
        let out = home.bp(&["gc", "--json"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let document: Value = serde_json::from_slice(&out.stdout).unwrap();
        document["service_gc"][0]["outcome"] == "destroyed"
    });
    let told = &home.got("log")[2..];
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["event"], "service.exited");
    assert_eq!(told[0]["service"]["name"], "web");
    assert_eq!(told[0]["service"]["process"]["pid"], web);
}

/// Nobody was there to tell when the service ended. That takes `branchpod events`.
#[test]
fn a_crash_is_not_told_but_the_new_start_is() {
    let home = Home::new();
    home.plugin("log", "", "");
    let run = if cfg!(windows) {
        let script =
            "if exist go (ping -n 300 127.0.0.1 > nul) else (ping -n 3 127.0.0.1 > nul & exit 3)";
        vec!["cmd", "/d", "/c", script]
    } else {
        vec!["sh", "-c", "[ -e go ] && exec sleep 300; sleep 1; exit 3"]
    };
    let config = format!("[[service]]\nname = \"web\"\nrun = {}\n", json!(run));
    let worktree = home.worktree("wt", &config, LOG);
    home.run("up", &worktree, 0);
    until("the service still runs", || {
        let status = home.bp(&["status", worktree.to_str().unwrap()]);
        status.status.code() == Some(4)
    });
    let before = home.got("log");
    fs::write(worktree.join("go"), "").unwrap();
    let (up, _) = home.run("up", &worktree, 0);
    assert_eq!(up["outcome"], "restarted");
    let told = &home.got("log")[before.len()..];
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["event"], "service.started");
    assert_ne!(
        told[0]["service"]["process"],
        before[0]["service"]["process"]
    );
}

#[test]
fn a_failed_up_is_told_and_a_refused_one_is_not() {
    let home = Home::new();
    home.plugin("log", "", "");
    let config = "[[command]]\nname = \"app\"\ncreate = [\"branchpod-test-no-such-program\"]\n";
    let worktree = home.worktree("wt", config, LOG);
    home.run("up", &worktree, 1);
    assert_eq!(home.events("log"), ["pod.failed"]);
    assert_eq!(home.got("log")[0]["pod"]["unfinished"], "up");
    let (refused, _) = home.run("up", &worktree, 1);
    assert_eq!(refused["error"]["code"], "down_first");
    assert_eq!(home.events("log"), ["pod.failed"]);
    home.run("down", &worktree, 0);
    assert_eq!(home.events("log"), ["pod.failed", "pod.down"]);
}

#[test]
fn a_down_that_leaves_something_is_told_each_time() {
    let home = Home::new();
    home.plugin("log", "", "");
    let bp = env!("CARGO_BIN_EXE_branchpod");
    let at = home.base.join("wt");
    let at = at.to_str().unwrap();
    home.plugin(
        "asks",
        &format!("\"{bp}\" status --json \"{at}\" > \"%~dp0status\"\r\nexit /b 0"),
        &format!("'{bp}' status --json '{at}' > \"${{0%/*}}/status\"\nexit 0"),
    );
    let (create, destroy) = if cfg!(windows) {
        let destroy = "if not exist ok exit 1";
        (
            vec!["cmd", "/d", "/c", "exit 0"],
            vec!["cmd", "/d", "/c", destroy],
        )
    } else {
        (vec!["true"], vec!["sh", "-c", "[ -e ok ]"])
    };
    let (create, destroy) = (json!(create), json!(destroy));
    let config = format!("[[command]]\nname = \"app\"\ncreate = {create}\ndestroy = {destroy}\n");
    let plugins = format!("{LOG}[plugin.asks]\ntimeout_seconds = 60\n");
    let worktree = home.worktree("wt", &config, &plugins);
    home.run("up", &worktree, 0);
    let (down, _) = home.run("down", &worktree, 3);
    assert_eq!(down["outcome"], "left");
    // `down` has let go of the pod.
    let status = fs::read(home.bin.join("status")).unwrap();
    let status: Value = serde_json::from_slice(&status).unwrap();
    assert_eq!(status["pod"]["unfinished"], "down", "{status:#}");
    assert_eq!(status["health"]["state"], "degraded", "{status:#}");
    home.run("down", &worktree, 3);
    fs::write(worktree.join("ok"), "").unwrap();
    home.run("down", &worktree, 0);
    let events = ["pod.up", "pod.failed", "pod.failed", "pod.down"];
    assert_eq!(home.events("log"), events);
    assert_eq!(home.got("log")[1]["pod"]["unfinished"], "down");
}

/// One start of the plugin for all pods.
#[test]
fn gc_tells_of_every_pod_at_once() {
    let home = Home::new();
    home.plugin(
        "log",
        "echo x>> \"%~dp0starts\"",
        "echo x >> \"${0%/*}/starts\"",
    );
    let mut gone = Vec::new();
    for name in ["a", "b"] {
        let worktree = home.worktree(name, PORT, LOG);
        home.run("up", &worktree, 0);
        fs::rename(&worktree, home.base.join("moved")).unwrap();
        fs::remove_dir_all(home.base.join("moved")).unwrap();
        gone.push(json!(worktree));
    }
    let out = home.bp(&["gc", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let document: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(document["pods"].as_array().unwrap().len(), 2);
    let got = &home.got("log")[2..];
    let told: Vec<&Value> = got.iter().map(|e| &e["pod"]["worktree"]).collect();
    assert_eq!(told, gone.iter().collect::<Vec<_>>());
    assert!(got.iter().all(|e| e["event"] == "gc.cleaned"), "{got:?}");
    let starts = fs::read_to_string(home.bin.join("starts")).unwrap();
    assert_eq!(starts.lines().count(), 3);
}
