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
    cmd.current_dir(root)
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
    drop(input);
    let output = bounded(exec);
    assert!(output.status.success());
    assert!(!output.stdout.is_empty());
    assert!(bounded(down).status.success());
}
