//! Foreground commands in an existing pod. Only synthetic repositories and a private store.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BP: &str = env!("CARGO_BIN_EXE_branchpod");
const WAIT: Duration = Duration::from_secs(20);

fn repo(root: &Path) {
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    fs::write(root.join("branchpod.toml"), "version = 1\n").unwrap();
}

fn bp(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BP);
    cmd.env_remove("BP_LOG")
        .current_dir(root)
        .env_remove("BP_MAX_PODS")
        .env_remove("BP_MIN_FREE_MEMORY")
        .env("BRANCHPOD_HOME", root.join("home"))
        .args(args);
    cmd
}

fn ok(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
}

fn failed(out: Output, code: i32) -> String {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    String::from_utf8(out.stderr).unwrap()
}

#[test]
fn argv_context_and_one_hook_without_services() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work tree-é");
    repo(&root);
    fs::write(root.join("fixture"), "[test]\nvalue = two words\n").unwrap();
    fs::write(
        root.join("branchpod.toml"),
        r#"version = 1
[port.web]
range = [41000, 41999]
[[command]]
name = 'app'
create = ['git', 'config', '--file', 'fixture', 'test.value']
start = ['never-start-this']
[readiness]
run = ['git', 'config', '--file', 'checked', '--add', 'test.web', '{{port.web}}']
timeout_seconds = 10
"#,
    )
    .unwrap();
    ok(&mut bp(&root, &["up"]));
    assert!(!root.join("checked").exists());
    fs::remove_file(root.join("fixture")).unwrap();
    let out = ok(bp(&root, &["exec"])
        .current_dir(dir.path())
        .arg(&root)
        .args([
            "--",
            "git",
            "rev-parse",
            "--sq-quote",
            "--help",
            "--json",
            "",
            "a b",
            ";",
            "--",
            "{{command.app.stdout}}",
            "{{port.web}}",
        ]));
    let checked = fs::read_to_string(root.join("checked")).unwrap();
    let ports: Vec<_> = checked
        .lines()
        .filter_map(|s| s.trim().strip_prefix("web = "))
        .collect();
    assert_eq!(ports.len(), 1);
    assert!((41000..42000).contains(&ports[0].parse::<u16>().unwrap()));
    assert_eq!(
        out,
        format!(
            " '--help' '--json' '' 'a b' ';' '--' 'two words' '{}'\n",
            ports[0]
        )
    );
}

#[test]
fn changed_limits_do_not_block_exec_in_an_existing_pod() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    fs::write(
        root.join("branchpod.toml"),
        "version=1\n[port.web]\nrange=[41000,41999]",
    )
    .unwrap();
    ok(&mut bp(root, &["up"]));
    fs::write(
        root.join("branchpod.local.toml"),
        "max_pods=0\nmin_free_memory='1000000000 GiB'",
    )
    .unwrap();
    let usage = ok(&mut bp(root, &["usage", "--json"]));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&usage).unwrap()["usage"]["can_up"],
        false
    );
    ok(&mut bp(root, &["exec", "--", "git", "--version"]));
    ok(&mut bp(root, &["down"]));
}

#[test]
fn usage_preflight_and_hook_failures_do_not_run_the_program() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    for args in [
        &["exec", "git"][..],
        &["exec", "--"],
        &["exec", "--json", "--", "git"],
    ] {
        failed(bp(root, args).output().unwrap(), 2);
    }
    let run = || {
        bp(
            root,
            &[
                "exec", "--", "git", "config", "--file", "ran", "test.x", "1",
            ],
        )
        .output()
        .unwrap()
    };
    assert!(failed(run(), 1).contains("branchpod up"));
    let config = root.join("branchpod.toml");
    fs::write(&config, "version = 1\n[readiness]\nrun = ['git', 'config', '--file', 'missing', 'test.x']\ntimeout_seconds = 10\n").unwrap();
    ok(&mut bp(root, &["up"]));
    let err = failed(
        bp(root, &["exec", "--", "git", "private-{{unknown}}"])
            .output()
            .unwrap(),
        1,
    );
    assert!(
        err.contains("exec argument 1") && !err.contains("private-"),
        "{err}"
    );
    assert!(failed(run(), 1).contains("readiness"));
    fs::write(config, "version = 1\n").unwrap();
    assert!(failed(run(), 1).contains("config has changed"));
    assert!(!root.join("ran").exists());
}

#[test]
fn child_status_and_streams_and_no_holder_left() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    ok(&mut bp(root, &["up"]));
    let err = failed(
        bp(
            root,
            &["exec", "--", "./private-nonexistent", "private-token"],
        )
        .output()
        .unwrap(),
        1,
    );
    assert!(!err.contains("private-"), "{err}");
    #[cfg(unix)]
    {
        let out = bp(
            root,
            &[
                "exec",
                "--",
                "sh",
                "-c",
                "printf %s \"$TEST_VALUE\"; printf problem >&2; exit 42",
            ],
        )
        .env("TEST_VALUE", "two words")
        .output()
        .unwrap();
        assert_eq!(out.stdout, b"two words");
        assert_eq!(out.stderr, b"problem");
        assert_eq!(out.status.code(), Some(42));
        failed(
            bp(root, &["exec", "--", "sh", "-c", "kill -TERM $$"])
                .output()
                .unwrap(),
            143,
        );
    }
    #[cfg(windows)]
    failed(
        bp(root, &["exec", "--", "cmd", "/d", "/c", "exit", "513"])
            .output()
            .unwrap(),
        513,
    );
    let mut exits = Vec::new();
    for item in fs::read_dir(root.join("home/runs")).unwrap() {
        let path = item.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("two words"));
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        if rows[1]["argv"][0] == "exec" {
            assert_eq!(
                rows[0]["run_id"],
                path.file_stem().unwrap().to_str().unwrap()
            );
            assert!(rows.iter().any(|row| row["pod"].is_string()));
            assert!(
                rows.iter()
                    .any(|row| row["fields"]["role"] == "exec" && row["elapsed_us"].is_number())
            );
            exits.push(rows.last().unwrap()["exit"].as_i64().unwrap());
        }
    }
    exits.sort_unstable();
    #[cfg(unix)]
    assert_eq!(exits, [1, 42, 143]);
    #[cfg(windows)]
    assert_eq!(exits, [1, 513]);
    assert!(
        !fs::read_dir(root.join("home/locks")).unwrap().any(|e| e
            .unwrap()
            .path()
            .extension()
            .is_some_and(|s| s == "holder"))
    );
}

fn bounded(mut child: Child) -> Output {
    let end = Instant::now() + WAIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            panic!("nested command hung");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn nested_locking_is_refused_even_through_another_pod() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    repo(&root.join("other"));
    ok(&mut bp(root, &["up"]));
    ok(&mut bp(root, &["up", "other"]));
    for args in [
        &["up"][..],
        &["down"],
        &[
            "exec",
            "other",
            "--",
            BP,
            "exec",
            "..",
            "--",
            "git",
            "--version",
        ],
    ] {
        let child = bp(root, &["exec", "--", BP])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let err = failed(bounded(child), 1);
        assert!(err.contains("inside its own"), "{err}");
    }
}

#[test]
fn down_waits_until_the_child_reads_eof() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    ok(&mut bp(root, &["up"]));
    let mut exec = bp(root, &["exec", "--", "git", "hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = exec.stdin.take().unwrap();
    input.write_all(b"hello\n").unwrap();
    let end = Instant::now() + WAIT;
    while bp(root, &["status", "--json"])
        .output()
        .unwrap()
        .status
        .code()
        != Some(5)
    {
        assert!(exec.try_wait().unwrap().is_none() && Instant::now() < end);
    }
    let down = waiting_down(root);
    drop(input);
    let output = bounded(exec);
    assert!(output.status.success());
    assert!(!output.stdout.is_empty());
    assert!(bounded(down).status.success());
}

fn waiting_down(root: &Path) -> Child {
    let mut down = bp(root, &["down"])
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = down.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(BufReader::new(stderr).lines().next());
    });
    let line = rx.recv_timeout(WAIT).unwrap().unwrap().unwrap();
    assert!(line.contains("waiting"), "{line}");
    assert!(down.try_wait().unwrap().is_none());
    down
}

#[test]
fn a_git_hook_cannot_redirect_discovery_branch_readiness_or_child() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    let other = root.join("other");
    repo(&other);
    for (path, branch) in [(root, "outer"), (&other, "inner")] {
        ok(Command::new("git").current_dir(path).args([
            "symbolic-ref",
            "HEAD",
            &format!("refs/heads/{branch}"),
        ]));
    }
    fs::write(
        other.join("branchpod.toml"),
        r#"version = 1
[readiness]
run = ['git', 'config', '--local', 'test.ready', '{{branch}}']
timeout_seconds = 10
"#,
    )
    .unwrap();
    ok(&mut bp(root, &["up"]));
    ok(&mut bp(root, &["up", "other"]));
    let mut run = bp(
        root,
        &[
            "exec",
            "other",
            "--",
            "git",
            "config",
            "--local",
            "test.ready",
        ],
    );
    run.env("GIT_DIR", root.join(".git"))
        .env("GIT_WORK_TREE", root)
        .env("GIT_COMMON_DIR", root.join(".git"))
        .env("GIT_INDEX_FILE", root.join(".git/index"));
    assert_eq!(ok(&mut run), "inner\n");
    assert!(
        !fs::read_to_string(root.join(".git/config"))
            .unwrap()
            .contains("ready")
    );
}

#[test]
fn never_fall_back_to_an_outer_pod_for_a_missing_nested_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    let inner = root.join("inner");
    repo(&inner);
    let sub = inner.join("sub");
    fs::create_dir(&sub).unwrap();
    ok(&mut bp(root, &["up"]));
    ok(&mut bp(root, &["up", "inner"]));
    let from = |cwd: &Path| {
        bp(root, &["exec", "--", "git", "--version"])
            .current_dir(cwd)
            .output()
            .unwrap()
    };
    assert!(from(&sub).status.success());
    fs::rename(inner.join(".git"), inner.join("saved")).unwrap();
    let explicit = bp(root, &["exec", "inner", "--", "git", "--version"])
        .output()
        .unwrap();
    for out in [explicit, from(&inner), from(&sub)] {
        assert!(failed(out, 1).contains("not a worktree root"));
    }
    // Even a directory without a recorded pod must not select the outer one by explicit path.
    fs::create_dir(root.join("plain")).unwrap();
    failed(
        bp(root, &["exec", "plain", "--", "git", "--version"])
            .output()
            .unwrap(),
        1,
    );
}

#[test]
fn follow_does_not_wait_for_exec_to_add_services() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    ok(&mut bp(root, &["up"]));
    let child = bp(root, &["exec", "--", BP, "logs", "-f"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(failed(bounded(child), 1).contains("has no services"));
}

#[cfg(unix)]
#[test]
fn a_second_home_does_not_hide_the_outer_exec_owner() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    ok(&mut bp(root, &["up"]));
    let script = r#"
        outer=$BRANCHPOD_HOME
        export BRANCHPOD_HOME=$PWD/second
        # As a version before 0.5.0 did it, without looking whose mark it was.
        rm .git/.branchpod
        "$1" up >/dev/null || exit 2
        exec "$1" exec -- env "BRANCHPOD_HOME=$outer" "$1" down
    "#;
    let child = bp(root, &["exec", "--", "sh", "-c", script, "sh", BP])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(failed(bounded(child), 1).contains("inside its own"));
}

#[test]
fn ctrl_c_keeps_the_lock_until_the_child_exits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    ok(&mut bp(root, &["up"]));
    let mut cmd = bp(root, &["exec", "--"]);
    cmd.arg(std::env::current_exe().unwrap())
        .args(["--exact", "interrupt_child", "--ignored", "--nocapture"])
        .env("BP_TEST_PRIVATE_CONSOLE", "1")
        .stdin(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut cmd,
        windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE,
    );
    let mut child = cmd.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{}", child.id()).unwrap();
    let end = Instant::now() + WAIT;
    while !root.join("interrupted").exists() {
        assert!(child.try_wait().unwrap().is_none() && Instant::now() < end);
        std::thread::sleep(Duration::from_millis(20));
    }
    let down = waiting_down(root);
    drop(input);
    assert!(bounded(child).status.success());
    assert!(bounded(down).status.success());
}

#[test]
#[ignore = "child of ctrl_c_keeps_the_lock_until_the_child_exits"]
fn interrupt_child() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RECEIVED: AtomicBool = AtomicBool::new(false);
    if std::env::var_os("BP_TEST_PRIVATE_CONSOLE").is_none() {
        return;
    }
    let mut lines = std::io::stdin().lines();
    let parent: u32 = lines.next().unwrap().unwrap().parse().unwrap();
    #[cfg(unix)]
    {
        extern "C" fn catch(_: libc::c_int) {
            RECEIVED.store(true, Ordering::Relaxed);
        }
        // SAFETY: verify the private group before signalling it. The handler only sets a flag.
        unsafe {
            assert_eq!(libc::getpgrp() as u32, parent);
            assert_eq!(libc::getppid() as u32, parent);
            let old = libc::signal(libc::SIGINT, catch as *const () as libc::sighandler_t);
            assert_eq!(old, libc::SIG_DFL);
            assert_eq!(libc::kill(0, libc::SIGINT), 0);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::*;
        unsafe extern "system" fn catch(event: u32) -> i32 {
            if event == CTRL_C_EVENT {
                RECEIVED.store(true, Ordering::Relaxed);
                return 1;
            }
            0
        }
        // SAFETY: only broadcast in the private console containing exactly bp and this helper.
        unsafe {
            let mut ids = [0; 2];
            assert_eq!(GetConsoleProcessList(ids.as_mut_ptr(), 2), 2);
            assert!(ids.contains(&parent) && ids.contains(&std::process::id()));
            assert_ne!(SetConsoleCtrlHandler(Some(catch), 1), 0);
            assert_ne!(GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0), 0);
        }
    }
    let end = Instant::now() + WAIT;
    while !RECEIVED.load(Ordering::Relaxed) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write("interrupted", "").unwrap();
    assert!(lines.next().is_none());
}

#[test]
fn exec_closes_the_timeline_before_exiting_with_child_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root);
    ok(&mut bp(root, &["up"]));
    let mut cmd = bp(root, &["exec", "--trace", "trace.json", "--"]);
    #[cfg(unix)]
    cmd.args(["sh", "-c", "exit 42"]);
    #[cfg(windows)]
    cmd.args(["cmd", "/d", "/c", "exit", "42"]);
    failed(cmd.output().unwrap(), 42);
    let spans: Vec<serde_json::Value> =
        serde_json::from_slice(&fs::read(root.join("trace.json")).unwrap()).unwrap();
    assert!(
        spans
            .iter()
            .any(|row| row["name"] == "child" && row["args"]["role"] == "exec")
    );
    assert!(spans.iter().any(|row| row["name"] == "exec"));
}
