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

/// A pod with copies, directories, links and a command whose `destroy` fails; nothing is edited.
fn setup_with_directories(base: &Path) -> (Setup, PathBuf) {
    let s = setup(base);
    let main = s.worktree.with_file_name("main-caf\u{e9}");
    for dir in ["vendor", "modules", "linked"] {
        fs::create_dir(main.join(dir)).unwrap();
        fs::write(main.join(dir).join("a.txt"), "main").unwrap();
    }
    let more = "[[file]]\npath = \"vendor\"\nmode = \"copy\"\n\
        [[file]]\npath = \"modules\"\nmode = \"link\"\n\
        [[file]]\npath = \"linked\"\nmode = \"link\"\n\
        [[command]]\nname = \"app\"\ncreate = [\"git\", \"--version\"]\n\
        destroy = [\"git\", \"no-such-command\"]\n";
    fs::write(main.join("branchpod.local.toml"), CONFIG.to_owned() + more).unwrap();
    let (code, stdout, stderr) = s.bp(&["up"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    (s, main)
}

impl Setup {
    /// Makes the next `down` succeed: says that the command is undone.
    fn forget_the_command(&self) {
        let pods = fs::read_dir(self.home.join("pods")).unwrap();
        let ledger = pods
            .map(|e| e.unwrap().path().join("ledger.jsonl"))
            .find(|p| p.exists())
            .unwrap();
        let entry =
            json!({ "v": 1, "ts_ms": 1, "kind": "command", "name": "app", "op": "destroyed" });
        let text = fs::read_to_string(&ledger).unwrap();
        fs::write(&ledger, format!("{text}{entry}\n")).unwrap();
    }
}

/// `bp` did not make what is in a new worktree at the path of the old one.
#[test]
fn files_of_a_new_worktree_at_the_same_path_are_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, main) = setup_with_directories(tmp.path());
    // The links first: not every git removes a junction as a link.
    for link in ["modules", "linked"] {
        let link = s.worktree.join(link);
        fs::remove_dir(&link)
            .or_else(|_| fs::remove_file(&link))
            .unwrap();
    }
    let git = |args: &[&str]| {
        let status = Command::new("git").arg("-C").arg(&main).args(args).status();
        assert!(status.unwrap().success(), "git {args:?}");
    };
    let path = s.worktree.to_str().unwrap();
    git(&["worktree", "remove", "--force", path]);
    git(&["worktree", "add", "-q", path, "feature"]);
    // A directory of its own where `bp` had made a link, too.
    let mine = ["conf/.env", "notes.txt", "vendor/a.txt", "modules/a.txt"];
    for file in mine {
        let file = s.worktree.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "mine").unwrap();
    }
    let link = s.worktree.join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(main.join("linked"), &link).unwrap();
    #[cfg(windows)]
    junction::create(main.join("linked"), &link).unwrap();

    let assert_mine = || {
        for file in mine {
            let text = fs::read_to_string(s.worktree.join(file)).unwrap();
            assert_eq!(text, "mine", "{file}");
        }
        assert!(fs::symlink_metadata(&link).is_err(), "only the link goes");
        assert!(main.join("linked/a.txt").exists());
    };
    let (code, stdout, stderr) = s.bp(&["down"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    for line in [
        "nothing to undo file       conf/.env",
        "nothing to undo file       vendor",
        "nothing to undo file       modules",
        "destroyed       file       linked",
        "left            command    app",
    ] {
        assert!(stdout.contains(line), "{line}: {stdout}");
    }
    assert_mine();
    let (code, _, _) = s.bp(&["down"]);
    assert_eq!(code, 3);
    s.forget_the_command();
    let (code, stdout, stderr) = s.bp(&["down"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert!(stdout.ends_with("clean\n"), "{stdout}");
    assert_mine();
    let (_, stdout, _) = s.bp(&["down"]);
    assert!(stdout.starts_with("no pod"), "{stdout}");
}

/// `git worktree remove` that failed halfway leaves files without a `.git`.
#[test]
fn files_of_a_half_removed_worktree_are_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, main) = setup_with_directories(tmp.path());
    fs::remove_file(s.worktree.join(".git")).unwrap();
    let (code, stdout, stderr) = s.bp(&["down"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stdout.contains("left            command    app"),
        "{stdout}"
    );
    assert_eq!(fs::read_dir(&s.worktree).unwrap().count(), 0, "{stdout}");
    assert!(main.join("linked/a.txt").exists());
}

/// What a failed `down` left is still known as the pod's: the mark goes last.
#[test]
fn a_repeated_down_still_knows_its_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, _) = setup_with_directories(tmp.path());
    let file = s.worktree.join("url.txt");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let (code, stdout, stderr) = s.bp(&["down"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stdout.contains("left            file       url.txt"),
        "{stdout}"
    );
    fs::remove_dir(&file).unwrap();
    fs::write(&file, EDITED).unwrap();
    s.forget_the_command();
    let (code, stdout, stderr) = s.bp(&["down"]);
    assert_eq!((code, stderr.as_str()), (0, ""), "{stdout}");
    assert!(
        stdout.contains("destroyed       file       url.txt"),
        "{stdout}"
    );
    assert!(!file.exists());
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
