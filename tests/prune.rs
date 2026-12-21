//! Only synthetic leftovers, with a private pod store and repository.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        f.git(&["init", "-q"]);
        f
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(self.root())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn run(&self, args: &[&str], code: i32) -> Value {
        self.run_from(self.root(), args, code)
    }

    fn run_from(&self, cwd: &Path, args: &[&str], code: i32) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_branchpod"))
            .current_dir(cwd)
            .env("BRANCHPOD_HOME", self.root().join("state"))
            .args(["prune", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        if code == 2 {
            return Value::Null;
        }
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(doc["schema"], 1);
        if code == 1 {
            assert!(doc["error"].is_object());
        }
        doc
    }
}

#[cfg(unix)]
fn link(target: &Path, path: &Path) {
    std::os::unix::fs::symlink(target, path).unwrap();
}
#[cfg(windows)]
fn link(target: &Path, path: &Path) {
    junction::create(target, path).unwrap();
}

#[test]
fn scan_then_remove_links_but_not_their_targets() {
    let f = Fixture::new();
    let target = f.dir("target");
    fs::write(target.join("keep"), "safe").unwrap();
    let nested = f.dir("scan/путь/a/b");
    link(&target, &nested.join("dep"));
    link(&target, &f.root().join("scan/root-link"));
    f.dir("scan/empty");
    fs::write(f.dir("scan/files").join("file"), "keep").unwrap();
    for args in [
        vec![],
        vec!["--scan", "scan", "--yes"],
        vec!["--scan", "scan", "--force"],
        vec!["--scan", "scan", "target"],
    ] {
        f.run(&args, 2);
    }
    let doc = f.run(&["--scan", "scan"], 0);
    assert_eq!(doc["outcome"], "scan");
    let items = doc["candidates"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["reason"], "links_only");
    assert_eq!(f.run(&["scan/путь"], 0)["outcome"], "dry_run");
    assert!(nested.join("dep/keep").exists());
    f.run(&["scan/root-link/", "--yes", "--force"], 1);
    assert_eq!(f.run(&["scan/путь", "--yes"], 0)["outcome"], "removed");
    assert!(!f.root().join("scan/путь").exists());
    assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "safe");
}

#[test]
fn force_only_waives_missing_proof() {
    let f = Fixture::new();
    let file = f.dir("ordinary").join("edit");
    fs::write(&file, "safe").unwrap();
    f.run(&["ordinary", "--yes"], 1);
    assert_eq!(
        f.run(&["ordinary", "--force"], 0)["candidates"][0]["reason"],
        "forced"
    );
    assert!(file.exists());
    f.run(&["ordinary", "--force", "--yes"], 0);
    assert!(!file.exists());
    f.dir("outer/nested/.git");
    f.dir("state/pods/example");
    f.dir("pod");
    let meta = serde_json::json!({"v":1,"id":"example","worktree":dunce::canonicalize(f.root().join("pod")).unwrap()});
    fs::write(
        f.root().join("state/pods/example/pod.json"),
        meta.to_string(),
    )
    .unwrap();
    for path in [
        "outer",
        "outer/nested",
        ".git",
        ".git/objects",
        "state",
        "pod",
    ] {
        f.run(&[path, "--yes", "--force"], 1);
        assert!(f.root().join(path).is_dir());
    }
}

#[test]
fn gitfile_requires_a_real_repository_and_an_absent_registration() {
    let f = Fixture::new();
    let file = f.dir("left").join(".git");
    f.dir("left/sub");
    for text in [
        "gitdir: sub/../../.git/worktrees/gone",
        "broken",
        "gitdir: ../missing/.git/worktrees/name",
        "gitdir: ../.git",
    ] {
        fs::write(&file, text).unwrap();
        f.run(&["left", "--force", "--yes"], 1);
        assert!(file.is_file());
    }
    fs::write(&file, "gitdir: ../.git/worktrees/gone\n").unwrap();
    fs::write(f.root().join("left/edit"), "edit").unwrap();
    assert_eq!(
        f.run(&["left", "--yes"], 0)["candidates"][0]["reason"],
        "dead_gitfile"
    );
    assert!(!file.exists());
}

#[test]
fn registered_worktree_stays_protected_even_without_gitfile() {
    let f = Fixture::new();
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "initial",
        "--allow-empty",
    ]);
    f.git(&["worktree", "add", "--detach", "-q", "live"]);
    f.git(&["init", "-q", "inner"]);
    f.git(&["worktree", "add", "--detach", "-q", "inner/other"]);
    fs::remove_file(f.root().join("inner/other/.git")).unwrap();
    let target = f.dir("target");
    link(&target, &f.root().join("inner/other/link"));
    let inner = f.root().join("inner");
    f.run_from(&inner, &["other", "--yes"], 1);
    assert!(inner.join("other/link").exists());
    f.run(&["live", "--force", "--yes"], 1);
    fs::remove_file(f.root().join("live/.git")).unwrap();
    f.run(&["live", "--force", "--yes"], 1);
    assert!(f.root().join("live").is_dir());
}

#[test]
fn a_busy_pod_lock_prevents_removal_at_a_reused_path() {
    let f = Fixture::new();
    f.dir("old");
    f.run(&["old", "--force", "--yes"], 0);
    let lock = fs::read_dir(f.root().join("state/locks"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
        .unwrap();
    file.lock().unwrap();
    let old = f.dir("old");
    f.run(&["old", "--force", "--yes"], 1);
    assert!(old.is_dir());
}

#[test]
fn force_does_not_follow_a_path_out_of_git_admin_data() {
    let f = Fixture::new();
    let target = f.dir("outside");
    let child = f.dir("outside/child");
    link(&target, &f.root().join(".git/alias"));
    f.run(&[".git/alias/child", "--force", "--yes"], 1);
    f.run(&["--scan", ".git/alias/child"], 1);
    assert!(child.is_dir());
}

#[test]
fn a_partial_registration_list_is_not_evidence_of_absence() {
    let f = Fixture::new();
    let path = f.dir("left");
    link(&f.dir("target"), &path.join("link"));
    // Git can silently skip this entry. The independent enumeration must fail closed.
    let entry = f.dir(".git/worktrees/broken");
    f.run(&["left", "--yes"], 1);
    assert!(path.join("link").exists());
    fs::write(entry.join("gitdir"), "not a backlink").unwrap();
    f.run(&["left", "--force", "--yes"], 1);
    assert!(path.join("link").exists());
}

#[cfg(unix)]
#[test]
fn an_unreadable_worktrees_directory_blocks_prune() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let left = f.dir("left");
    link(&f.dir("target"), &left.join("link"));
    let admin = f.dir(".git/worktrees");
    fs::set_permissions(&admin, fs::Permissions::from_mode(0o111)).unwrap();
    // A privileged test runner can still enumerate mode 111 directories.
    if fs::read_dir(&admin).is_err() {
        f.run(&["left", "--yes"], 1);
        assert!(left.join("link").exists());
    }
    fs::set_permissions(&admin, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn deep_links_only_tree_needs_no_stack_of_open_directories() {
    use std::os::unix::process::CommandExt;
    let f = Fixture::new();
    let nested = f.dir(&format!("deep/{}", "d/".repeat(300)));
    link(&f.dir("target"), &nested.join("dep"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_branchpod"));
    cmd.current_dir(f.root())
        .env("BRANCHPOD_HOME", f.root().join("state"))
        .args(["prune", "deep", "--yes"]);
    // SAFETY: only setrlimit and errno access between fork and exec, child only.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 128,
                rlim_max: 128,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!f.root().join("deep").exists());
}
