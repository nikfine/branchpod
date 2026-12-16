//! A caller that is not let through to the supervisor, as in a sandbox or as another user: that says
//! nothing about the pod, so nothing may be destroyed, or advised to be.
//!
//! The socket loses its permissions. That does not stop root, so then everything here runs as another
//! user. Windows has its test in `src/resume.rs`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// `nobody` on most systems; it need not exist.
const OTHER_USER: u32 = 65534;

fn is_root() -> bool {
    // SAFETY: plain system call without arguments.
    unsafe { libc::geteuid() == 0 }
}

struct Pod {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    worktree: PathBuf,
}

/// Tears the pod down even if the test fails, so that no service stays behind.
impl Drop for Pod {
    fn drop(&mut self) {
        self.allow(true);
        let _ = self.command("down").output();
    }
}

impl Pod {
    /// Brought up for real, with a command and a service.
    fn up() -> Pod {
        // Not in `$TMPDIR`, which is too long for a socket on macOS.
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        if is_root() {
            let id = Some(OTHER_USER);
            std::os::unix::fs::chown(&base, id, id).unwrap();
        }
        let worktree = base.join("wt");
        let pod = Pod {
            _tmp: tmp,
            base,
            worktree,
        };
        let git = pod
            .user("git")
            .args(["init", "-q"])
            .arg(&pod.worktree)
            .status();
        assert!(git.unwrap().success());
        let config = "version = 1\n\
             [[command]]\nname = 'app'\ncreate = ['touch', 'container']\ndestroy = ['rm', 'container']\n\
             [[service]]\nname = 'web'\nrun = ['sleep', '300']\n";
        fs::write(pod.worktree.join("branchpod.toml"), config).unwrap();
        let (code, up, stderr) = pod.json("up");
        assert_eq!(code, 0, "{up:#}{stderr}");
        pod
    }

    /// `program` as a user that permissions apply to, with a runtime directory of its own.
    fn user(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.base)
            .env("HOME", &self.base)
            .env("XDG_RUNTIME_DIR", &self.base)
            .env("BRANCHPOD_HOME", self.base.join("home"));
        if is_root() {
            command.uid(OTHER_USER).gid(OTHER_USER);
        }
        command
    }

    fn command(&self, command: &str) -> Command {
        let mut bp = self.user(env!("CARGO_BIN_EXE_branchpod"));
        bp.args([command, "--json"]).arg(&self.worktree);
        bp
    }

    /// Exit code, document and stderr.
    fn json(&self, command: &str) -> (i32, Value, String) {
        let out = self.command(command).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let document = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{command}: {e}: {stderr}"));
        (out.status.code().unwrap(), document, stderr)
    }

    /// Whether the user may connect to the supervisor.
    fn allow(&self, yes: bool) {
        for socket in fs::read_dir(self.base.join("branchpod"))
            .into_iter()
            .flatten()
        {
            let mode = if yes { 0o700 } else { 0 };
            let path = socket.unwrap().path();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    fn dir(&self) -> PathBuf {
        let mut pods = fs::read_dir(self.base.join("home/pods")).unwrap();
        pods.next().unwrap().unwrap().path()
    }

    /// All that `bp` has recorded.
    fn state(&self) -> [String; 2] {
        ["pod.json", "ledger.jsonl"].map(|name| fs::read_to_string(self.dir().join(name)).unwrap())
    }

    /// Rewrites `unfinished` in `pod.json`.
    fn set_unfinished(&self, value: Value) {
        let path = self.dir().join("pod.json");
        let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta["unfinished"] = value;
        fs::write(path, meta.to_string()).unwrap();
    }

    fn quoted(&self) -> String {
        format!("'{}'", self.worktree.display())
    }
}

fn assert_no_down(text: &str) {
    assert!(!text.contains("branchpod down"), "{text}");
}

fn is_there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

#[test]
fn a_supervisor_out_of_reach_is_no_reason_to_take_the_pod_down() {
    let pod = Pod::up();
    let container = pod.worktree.join("container");
    let before = pod.state();
    pod.allow(false);

    let (code, down, stderr) = pod.json("down");
    assert!(is_there(&container), "destroyed: {down:#}");
    assert_eq!(pod.state(), before);
    assert_eq!((code, &down["error"]["code"]), (1, &json!("failed")));
    let message = down["error"]["message"].as_str().unwrap();
    for text in [message, &stderr] {
        assert!(
            text.contains("was denied") && text.contains("outside of the sandbox"),
            "{text}"
        );
    }

    let (code, status, _) = pod.json("status");
    assert_eq!(code, 4);
    let supervisor = status["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "supervisor")
        .unwrap();
    assert_eq!(supervisor["runtime"]["state"], "unresponsive");
    let error = supervisor["runtime"]["error"].as_str().unwrap();
    assert!(error.starts_with("cannot connect to "), "{error}");
    let hint = status["health"]["hint"].as_str().unwrap();
    let step = format!(
        "run `branchpod status {}` outside of the sandbox, or as that user",
        pod.quoted()
    );
    assert!(
        hint.contains("was denied") && hint.ends_with(&step),
        "{hint}"
    );
    assert_no_down(hint);

    let (code, up, stderr) = pod.json("up");
    assert_eq!((code, &up["error"]["code"]), (1, &json!("failed")));
    let message = up["error"]["message"].as_str().unwrap();
    assert!(message.contains("was denied"), "{message}");
    let hint = up["error"]["hint"].as_str().unwrap();
    let step = format!(
        "outside of the sandbox, or as that user: branchpod up {}",
        pod.quoted()
    );
    assert!(hint.ends_with(&step), "{hint}");
    for text in [message, hint, &stderr] {
        assert_no_down(text);
    }
    assert_eq!(pod.state(), before);

    // Whatever else is wrong can only be told, and dealt with, from where access is allowed.
    pod.set_unfinished(json!("up"));
    let (_, status, _) = pod.json("status");
    assert_no_down(status["health"]["hint"].as_str().unwrap());
    let unfinished = pod.state();
    assert_eq!(pod.json("down").0, 1);
    assert_eq!(pod.state(), unfinished);
    pod.set_unfinished(Value::Null);

    // Nothing was wrong with it.
    pod.allow(true);
    let (code, status, _) = pod.json("status");
    assert_eq!(code, 0, "{status:#}");
    assert_eq!(pod.json("up").1["outcome"], "already_up");
    let (code, down, stderr) = pod.json("down");
    assert_eq!(code, 0, "{down:#}{stderr}");
    assert!(!is_there(&container));
}
