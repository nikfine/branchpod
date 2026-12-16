//! `bp up` as a user or a hook runs it: what it prints, and a pod that is there already.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git").arg("-C").arg(dir).args(args).status();
    assert!(status.unwrap().success(), "git {args:?}");
}

fn repository(path: &Path) {
    fs::create_dir(path).unwrap();
    git(path, &["init", "-q"]);
    let commit = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ];
    git(path, &commit);
}

/// Git sets `GIT_DIR` for its hooks, which need not be about the worktree that `bp` is called for.
#[test]
fn a_git_hook_finds_the_same_pod() {
    let tmp = tempfile::tempdir().unwrap();
    let base = dunce::canonicalize(tmp.path()).unwrap();
    let (main, other) = (base.join("main-\u{e9}"), base.join("other"));
    repository(&main);
    repository(&other);
    let worktree = base.join("wt");
    git(
        &main,
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
    );
    let config = "version = 1\n[port.web]\nrange = [41000, 41999]\n";
    fs::write(worktree.join("branchpod.toml"), config).unwrap();

    let run = |command: &str, hook: bool| {
        let mut bp = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        bp.arg(command).arg(&worktree);
        bp.env("BRANCHPOD_HOME", base.join("home"));
        if hook {
            bp.env("GIT_DIR", other.join(".git"));
        }
        let out = bp.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    };
    for hook_first in [true, false] {
        assert!(run("up", hook_first).ends_with("\nup\n"));
        assert!(!other.join(".git/.branchpod").exists());
        assert!(run("up", !hook_first).ends_with("\nalready up\n"));
        assert!(run("down", hook_first).contains("clean"));
        assert!(!main.join(".git/worktrees/wt/.branchpod").exists());
    }

    // One ledger for each time the pod was there, with nothing of the other.
    let history = fs::read_dir(base.join("home/history")).unwrap();
    let ledgers: Vec<String> = history
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert_eq!(ledgers.len(), 2);
    for ledger in ledgers {
        for op in ["intent", "created", "destroyed"] {
            let op = format!(r#""op":"{op}""#);
            assert_eq!(ledger.matches(&op).count(), 1, "{ledger}");
        }
    }
}

/// A worktree with `config`, and the command that runs `bp up` on it.
struct Setup {
    _tmp: tempfile::TempDir,
    worktree: PathBuf,
}

impl Setup {
    fn new(config: &str) -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = dunce::canonicalize(tmp.path()).unwrap().join("wt \u{e9}");
        repository(&worktree);
        fs::write(worktree.join("branchpod.toml"), config).unwrap();
        Setup {
            _tmp: tmp,
            worktree,
        }
    }

    fn up(&self) -> Command {
        let mut bp = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        bp.arg("up").arg(&self.worktree);
        bp.env("BRANCHPOD_HOME", self.worktree.with_file_name("home"));
        bp
    }
}

fn texts(out: &Output) -> (String, String) {
    let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
    (text(&out.stdout), text(&out.stderr))
}

const PORT: &str = "[port.web]\nrange = [41000, 41999]\n";

/// One `[[command]]` named `app`, from a script for each shell.
fn command(windows: &str, unix: &str) -> String {
    let argv = if cfg!(windows) {
        vec!["cmd", "/d", "/c", windows]
    } else {
        vec!["sh", "-c", unix]
    };
    let argv = serde_json::to_string(&argv).unwrap();
    format!("[[command]]\nname = 'app'\ncreate = {argv}\n")
}

#[test]
fn a_failure_shows_the_worktree_what_was_done_and_how_to_run_it_again() {
    let typo = "[[command]]\nname = 'app'\ncreate = ['x', '{{port.wbe}}']\n";
    let broken = command("echo boom 1>&2 & exit 3", "echo boom >&2; exit 3");
    for (config, cause, lines) in [
        // The config is not even valid.
        ("version = 1\nnonsense = 1\n".to_owned(), "nonsense", 1),
        (format!("version = 1\n{PORT}{typo}"), "port.wbe", 1),
        (format!("version = 1\n{PORT}{broken}"), "boom", 2),
    ] {
        let s = Setup::new(&config);
        let out = s.up().output().unwrap();
        let (stdout, stderr) = texts(&out);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        let path = s.worktree.display();
        let header = stdout.lines().next().unwrap();
        assert!(
            header.starts_with("pod ") && header.ends_with(&format!(" ({path})")),
            "{stdout}"
        );
        assert_eq!(stdout.lines().count(), lines, "{stdout}");
        assert_eq!(stdout.contains("  port       web "), lines == 2, "{stdout}");
        let quote = if cfg!(windows) { '"' } else { '\'' };
        let path = format!("{quote}{path}{quote}");
        let down =
            format!("\nbranchpod: fix the cause and take the pod down: branchpod down {path}\n");
        let again = if lines == 2 {
            format!("{down}branchpod: and then run it again: branchpod up {path}\n")
        } else {
            format!("\nbranchpod: fix the cause and run it again: branchpod up {path}\n")
        };
        assert!(stderr.contains(cause), "{stderr}");
        assert!(stderr.ends_with(&again), "{stderr}");
        assert_eq!(
            stderr.matches("branchpod down").count(),
            lines - 1,
            "{stderr}"
        );
        // As the advice says: what is left refuses another `up`, whatever its cause.
        if lines == 2 {
            let (_, stderr) = texts(&s.up().output().unwrap());
            assert!(stderr.contains("already has resources"), "{stderr}");
            let again = again.replace(
                "fix the cause and take the pod down:",
                "take the pod down first:",
            );
            assert!(stderr.ends_with(&again), "{stderr}");
        }
    }
}

/// The command ends only once the line of the port has been read.
#[cfg(unix)]
#[test]
fn a_resource_is_printed_before_the_next_one_is_created() {
    use std::io::{BufRead, BufReader};

    let wait = "for i in $(seq 200); do [ -e go ] && exit 0; sleep 0.1; done; exit 1";
    let s = Setup::new(&format!("version = 1\n{PORT}{}", command("", wait)));
    let mut bp = s.up().stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(bp.stdout.take().unwrap()).lines();
    let mut next = || lines.next().unwrap().unwrap();
    assert!(next().starts_with("pod "));
    assert!(next().starts_with("  port "));
    fs::write(s.worktree.join("go"), "").unwrap();
    assert!(next().starts_with("  command "));
    assert_eq!(next(), "up");
    assert!(bp.wait().unwrap().success());
}

#[test]
fn output_that_nobody_reads_does_not_stop_up() {
    let closed = || std::io::pipe().unwrap().1;
    for (script, code) in [("echo x>made", 0), ("echo x>made & exit 3", 1)] {
        let unix = script.replace('&', ";");
        let s = Setup::new(&format!("version = 1\n{PORT}{}", command(script, &unix)));
        let status = s.up().stdout(closed()).stderr(closed()).status().unwrap();
        assert_eq!(status.code(), Some(code));
        assert!(s.worktree.join("made").exists());
    }
}
