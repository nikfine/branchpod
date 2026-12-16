//! A copy edited in the worktree, from `bp up` to `bp down`: it is removed like any other file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

const EDITED: &str = "PIN=1234\n";
const CONFIG: &str = "version = 1\n\
    [[file]]\npath = \"conf/.env\"\nmode = \"copy\"\n\
    [[file]]\npath = \"notes.txt\"\nmode = \"reflink\"\n\
    [[file]]\npath = \"url.txt\"\nmode = \"template\"\n";
const FILES: [&str; 3] = ["conf/.env", "notes.txt", "url.txt"];

struct Setup {
    home: PathBuf,
    worktree: PathBuf,
}

/// A main checkout and a linked worktree in `base`, with the files of [`CONFIG`]. Non-ASCII names.
fn setup(base: &Path) -> Setup {
    let base = dunce::canonicalize(base).unwrap();
    let main = base.join("main-caf\u{e9}");
    let worktree = base.join("feature-na\u{ef}ve");
    fs::create_dir_all(main.join("conf")).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(&main)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let path = worktree.to_str().unwrap();
    git(&["worktree", "add", "-q", "-b", "feature", path]);
    for file in FILES {
        fs::write(main.join(file), "pod {{pod.id}}").unwrap();
    }
    fs::write(main.join("branchpod.local.toml"), CONFIG).unwrap();
    Setup {
        home: base.join("home"),
        worktree,
    }
}

impl Setup {
    /// Exit code, stdout, stderr.
    fn bp(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_branchpod"))
            .args(args)
            .arg(&self.worktree)
            .env("BRANCHPOD_HOME", &self.home)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// `bp up`, and then every file is edited.
    fn up_and_edit(&self) {
        let (code, stdout, stderr) = self.bp(&["up"]);
        assert_eq!(code, 0, "{stdout}{stderr}");
        for file in FILES {
            fs::write(self.worktree.join(file), EDITED).unwrap();
        }
    }

    fn assert_down_removes_the_files(&self) {
        let (code, stdout, stderr) = self.bp(&["down"]);
        assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
        assert!(stdout.ends_with("clean\n"), "{stdout}");
        for file in FILES {
            assert!(!self.worktree.join(file).exists(), "{file}");
            let line = format!("  destroyed       file       {file}\n");
            assert!(stdout.contains(&line), "{stdout}");
        }
        assert!(!self.worktree.join("conf").exists());
    }
}

#[test]
fn edited_files_are_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.up_and_edit();
    s.assert_down_removes_the_files();
    assert!(!s.home.join("saved").exists());
}

/// The ledger of 0.2 has fingerprints, and the new path of a file that `down` was about to keep.
#[test]
fn a_pod_of_version_0_2_is_torn_down() {
    let tmp = tempfile::tempdir().unwrap();
    let s = setup(tmp.path());
    s.up_and_edit();

    let pods = fs::read_dir(s.home.join("pods")).unwrap();
    let pod = pods
        .map(|e| e.unwrap().path())
        .find(|p| p.join("ledger.jsonl").exists())
        .unwrap();
    let saved = s.home.join("saved").join(pod.file_name().unwrap());
    let kept = saved.join("1").join("conf").join(".env");
    let mut lines = Vec::new();
    for line in fs::read_to_string(pod.join("ledger.jsonl"))
        .unwrap()
        .lines()
    {
        let mut entry: Value = serde_json::from_str(line).unwrap();
        if entry["op"] == "created" {
            entry["data"]["fingerprint"] = json!({ "size": 4, "sha256": "c0ffee" });
        }
        lines.push(entry.to_string());
        if entry["op"] == "created" && entry["name"] == "conf/.env" {
            entry["op"] = json!("moved");
            entry["data"]["saved"] = json!([kept]);
            lines.push(entry.to_string());
        }
    }
    assert_eq!(lines.len(), 7);
    fs::write(pod.join("ledger.jsonl"), lines.join("\n") + "\n").unwrap();

    // The hash of a short secret gives it away.
    let (code, shown, _) = s.bp(&["status", "--json"]);
    assert_eq!(code, 0, "{shown}");
    for leak in ["fingerprint", "sha256", "c0ffee"] {
        assert!(!shown.contains(leak), "{shown}");
    }

    // Kept by an earlier version, of another file: not touched.
    let other = saved.join("0").join(".env");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, EDITED).unwrap();
    s.assert_down_removes_the_files();
    assert!(!kept.exists());
    assert_eq!(fs::read_to_string(&other).unwrap(), EDITED);
}
