//! One worktree and several branchpod homes: the pods have the same id in each, and so the same names of
//! containers. Files next to the worktree stand in for those.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git").arg("-C").arg(dir).args(args).status();
    assert!(status.unwrap().success(), "git {args:?}");
}

struct Setup {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    worktree: PathBuf,
}

impl Setup {
    /// The command fails if its "container" is there already, as `docker run --name` does.
    fn new() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let main = base.join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q"]);
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let commit = ["commit", "-q", "--allow-empty", "-m", "init"];
        git(&main, &[&who[..], &commit].concat());
        let setup = Setup {
            _tmp: tmp,
            worktree: base.join("wt \u{e9}"),
            base,
        };
        setup.add_worktree();
        setup
    }

    fn add_worktree(&self) {
        let main = self.base.join("main");
        let path = self.worktree.to_str().unwrap();
        git(&main, &["worktree", "add", "-q", "--detach", path]);
        let script = |windows: &str, unix: &str| {
            if cfg!(windows) {
                json!(["cmd", "/d", "/c", windows])
            } else {
                json!(["sh", "-c", unix])
            }
        };
        let create = script(
            "if exist ..\\bp-{{pod.id}} (echo name taken 1>&2 & exit 1) else (echo data> ..\\bp-{{pod.id}})",
            "if [ -e ../bp-{{pod.id}} ]; then echo name taken >&2; exit 1; fi; echo data > ../bp-{{pod.id}}",
        );
        let destroy = script(
            "if exist ..\\bp-{{pod.id}} del ..\\bp-{{pod.id}}",
            "rm -f ../bp-{{pod.id}}",
        );
        let config = format!(
            "version = 1\n[port.web]\nrange = [41000, 41999]\n\
             [[command]]\nname = 'app'\ncreate = {create}\ndestroy = {destroy}\n"
        );
        fs::write(self.worktree.join("branchpod.toml"), config).unwrap();
    }

    fn home(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    fn git_dir(&self) -> PathBuf {
        // Git may give the directory another name than the worktree has.
        let mut dirs = fs::read_dir(self.base.join("main").join(".git").join("worktrees")).unwrap();
        dirs.next().unwrap().unwrap().path()
    }

    fn bp(&self, home: impl AsRef<Path>, args: &[&str]) -> Command {
        let mut bp = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        bp.args(args)
            .arg(&self.worktree)
            .env("BRANCHPOD_HOME", home.as_ref())
            .env_remove("BP_MAX_PODS")
            .env_remove("BP_MIN_FREE_MEMORY")
            .current_dir(&self.base);
        bp
    }

    fn json(&self, home: impl AsRef<Path>, args: &[&str]) -> (i32, Value) {
        let args = [args, &["--json"]].concat();
        let out = self.bp(home, &args).output().unwrap();
        let document = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            let stderr = String::from_utf8_lossy(&out.stderr);
            panic!("{args:?}: {e}: {stderr}")
        });
        (out.status.code().unwrap(), document)
    }

    fn created(&self, home: impl AsRef<Path>, args: &[&str]) -> Value {
        let (code, up) = self.json(home, args);
        assert_eq!((code, &up["outcome"]), (0, &json!("created")), "{up:#}");
        up
    }

    /// The text of the error, which names `other`.
    fn refused(&self, home: impl AsRef<Path>, args: &[&str], other: &Path) -> (String, String) {
        let (code, up) = self.json(home, args);
        let error = &up["error"];
        assert_eq!((code, &error["code"]), (1, &json!("other_home")), "{up:#}");
        assert_eq!(up["resources"], json!([]), "{up:#}");
        let text = |key: &str| error[key].as_str().unwrap().to_owned();
        let (message, hint) = (text("message"), text("hint"));
        let other = other.to_str().unwrap();
        assert!(message.contains(other) && hint.contains(other), "{up:#}");
        // As a command to copy it would run with the home that is set now.
        assert!(!hint.contains("branchpod down"), "{hint}");
        (message, hint)
    }

    /// Without a word about the pod that was there before; and leaves nothing.
    fn takes_over(&self, home: &Path, args: &[&str]) {
        let up = self.created(home, args);
        assert_eq!(up["warnings"], json!([]));
        assert_eq!(self.json(home, &["up"]).1["outcome"], "already_up");
        assert_eq!(self.json(home, &["down"]).1["outcome"], "clean");
        let left: Vec<_> = contents(&self.git_dir()).into_keys().collect();
        let ours = |path: &&PathBuf| path.to_str().unwrap().contains(".branchpod");
        assert_eq!(left.iter().find(ours), None);
    }

    /// The stand-ins for containers.
    fn containers(&self) -> Vec<PathBuf> {
        let all = fs::read_dir(&self.base).unwrap().map(|e| e.unwrap().path());
        all.filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("bp-"))
            .collect()
    }

    fn remove_containers(&self) {
        for path in self.containers() {
            fs::remove_file(path).unwrap();
        }
    }
}

fn a_home(s: &Setup) -> PathBuf {
    s.home("home-a")
}

/// Everything below `dir`.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), Vec::new());
                dirs.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                found.insert(path, bytes);
            }
        }
    }
    found
}

/// Whatever `up` says in the other home, and even if its advice is followed.
#[test]
fn another_home_does_not_delete_the_containers_of_a_pod() {
    let s = Setup::new();
    s.created(s.home("home-a"), &["up"]);
    let containers = s.containers();
    assert_eq!(containers.len(), 1);
    assert_eq!(s.json(s.home("home-b"), &["up"]).0, 1);
    let (_, down) = s.json(s.home("home-b"), &["down"]);
    assert_eq!(s.containers(), containers, "{down:#}");
    let (code, up) = s.json(s.home("home-a"), &["up"]);
    assert_eq!((code, &up["outcome"]), (0, &json!("already_up")), "{up:#}");
}

#[test]
fn a_worktree_with_a_pod_in_another_home_is_refused_and_nothing_is_lost() {
    let s = Setup::new();
    let (a, b) = (s.home("home-a"), s.home("home-b"));
    s.created(&a, &["up"]);
    let places = || [&a, &s.worktree, &s.git_dir()].map(|dir| contents(dir));
    let (before, containers) = (places(), s.containers());
    assert_eq!(containers.len(), 1);

    for _ in 0..2 {
        let (message, hint) = s.refused(&b, &["up"], &a);
        assert!(message.contains(s.worktree.to_str().unwrap()), "{message}");
        assert!(hint.contains("BRANCHPOD_HOME"), "{hint}");
        // Somebody runs it all the same: there is nothing it could take down.
        let (code, down) = s.json(&b, &["down"]);
        assert_eq!((code, &down["outcome"]), (0, &json!("no_pod")));
    }
    assert!(places() == before, "something has changed");
    assert_eq!(s.containers(), containers);
    let pods = fs::read_dir(b.join("pods")).into_iter().flatten().count();
    assert_eq!(pods, 0);
    assert!(!b.join("ports.json").exists());
    let reservations = fs::read_dir(b.join("reservations"));
    assert_eq!(reservations.into_iter().flatten().count(), 0);

    let (code, status) = s.json(&a, &["status"]);
    assert_eq!((code, &status["health"]["state"]), (0, &json!("healthy")));
    let (code, up) = s.json(&a, &["up"]);
    assert_eq!((code, &up["outcome"]), (0, &json!("already_up")), "{up:#}");
    let (code, down) = s.json(&a, &["down"]);
    assert_eq!((code, &down["outcome"]), (0, &json!("clean")), "{down:#}");
    assert!(s.containers().is_empty());

    // The other home may have it now, and nothing is said about the first.
    s.takes_over(&b, &["up"]);
}

#[test]
fn a_home_or_a_pod_that_is_gone_does_not_keep_the_worktree() {
    for gone in ["home", "home, but used since", "pod"] {
        let s = Setup::new();
        let (a, b) = (s.home("home-a"), s.home("home-b"));
        s.created(&a, &["up"]);
        s.remove_containers();
        if gone == "pod" {
            fs::remove_dir_all(a.join("pods")).unwrap();
        } else {
            fs::remove_dir_all(&a).unwrap();
        }
        if gone.contains("used") {
            assert_eq!(s.json(&a, &["status"]).1["pod"], Value::Null);
            assert!(a.exists());
        }
        s.takes_over(&b, &["up"]);
    }
}

/// The user has to say that the pod is gone. One that is found is never passed over.
#[test]
fn a_home_that_cannot_be_judged_keeps_the_worktree_until_the_user_says_otherwise() {
    type Break = fn(&Setup, &Path);
    let pod_dir = |a: &Path| {
        let mut pods = fs::read_dir(a.join("pods")).unwrap();
        pods.next().unwrap().unwrap().path()
    };
    let of_another_system = if cfg!(windows) {
        "/home/u/bp"
    } else {
        "C:\\Users\\u\\bp"
    };
    let not_mounted: Break = |s, _| fs::rename(s.home("drive"), s.home("away")).unwrap();
    let another_drive: Break = |s, _| {
        fs::rename(s.home("drive"), s.home("away")).unwrap();
        fs::create_dir(s.home("drive")).unwrap();
    };
    let not_mounted_at_the_home: Break = |s, a| {
        fs::rename(a, s.home("away")).unwrap();
        fs::create_dir(a).unwrap();
    };
    let nothing: Break = |_, _| {};
    for (what, change) in [
        ("not mounted", not_mounted),
        ("another drive", another_drive),
        ("not mounted at the home", not_mounted_at_the_home),
        ("damaged", nothing),
        ("without pod.json", nothing),
        ("another system", nothing),
    ] {
        let s = Setup::new();
        fs::create_dir(s.home("drive")).unwrap();
        let (a, b) = (s.home("drive").join("home-a"), s.home("home-b"));
        s.created(&a, &["up"]);
        s.refused(&b, &["up", "--replace-mark"], &a);
        s.remove_containers();
        change(&s, &a);
        let mut other = a.clone();
        match what {
            "damaged" => fs::write(pod_dir(&a).join("pod.json"), "{").unwrap(),
            "without pod.json" => fs::remove_file(pod_dir(&a).join("pod.json")).unwrap(),
            "another system" => {
                let path = s.git_dir().join(".branchpod-home");
                let mut origin: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                origin["home"] = json!(of_another_system);
                fs::write(&path, origin.to_string()).unwrap();
                other = of_another_system.into();
            }
            _ => {}
        }
        let before = contents(&s.git_dir());
        let (message, hint) = s.refused(&b, &["up"], &other);
        assert!(message.contains("cannot be told"), "{what}: {message}");
        assert!(hint.contains("branchpod up --replace-mark "), "{hint}");
        assert!(contents(&s.git_dir()) == before, "{what}");
        assert!(s.containers().is_empty(), "{what}");
        s.takes_over(&b, &["up", "--replace-mark"]);
    }
}

/// Of version 0.4.0, which wrote the mark alone. Whose it is cannot be told.
#[test]
fn a_mark_without_a_home_is_replaced_with_a_warning() {
    let warned = |text: &Value| {
        let text = text.as_str().unwrap();
        assert!(text.contains("If you use another BRANCHPOD_HOME"), "{text}");
    };
    let s = Setup::new();
    let (a, b) = (s.home("home-a"), s.home("home-b"));
    s.created(&a, &["up"]);
    fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
    // The name is taken: before the advice to run `down` in the wrong home.
    let (code, up) = s.json(&b, &["up"]);
    assert_eq!((code, &up["error"]["code"]), (1, &json!("incomplete")));
    let hint = up["error"]["hint"].as_str().unwrap();
    assert!(hint.lines().nth(1).unwrap().contains("branchpod down"));
    warned(&json!(hint.lines().next()));

    // Or it has put its mark in the place of one of this version, whose home then says nothing.
    for replaced in [false, true] {
        let s = Setup::new();
        s.created(a_home(&s), &["up"]);
        if replaced {
            fs::write(s.git_dir().join(".branchpod"), "0123456789abcdef\n").unwrap();
        } else {
            fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
        }
        s.remove_containers();
        let up = s.created(s.home("home-b"), &["up"]);
        assert_eq!(up["warnings"].as_array().unwrap().len(), 1);
        warned(&up["warnings"][0]);
        let (_, up) = s.json(s.home("home-b"), &["up"]);
        assert_eq!(up["warnings"], json!([]), "only once");
    }
}

/// It compares the whole file with the id, and must be able to take down a pod of this version.
#[test]
fn version_0_4_0_can_read_the_mark() {
    let s = Setup::new();
    s.created(a_home(&s), &["up"]);
    let pods = fs::read_dir(a_home(&s).join("pods")).unwrap();
    let pod = pods.map(|e| e.unwrap().path()).next().unwrap();
    let meta: Value = serde_json::from_slice(&fs::read(pod.join("pod.json")).unwrap()).unwrap();
    let id = meta["mark"]["id"].as_str().unwrap();
    let mark = s.git_dir().join(".branchpod");
    assert_eq!(meta["mark"]["path"], json!(mark));
    assert_eq!(fs::read_to_string(&mark).unwrap(), format!("{id}\n"));

    // What it leaves behind says nothing about the next pod, and goes with that.
    let stale = s.git_dir().join(".branchpod-home");
    let left = fs::read(&stale).unwrap();
    assert_eq!(s.json(a_home(&s), &["down"]).0, 0);
    assert!(!stale.exists() && !mark.exists());
    fs::write(&stale, left).unwrap();
    s.takes_over(&s.home("home-b"), &["up"]);
    assert!(!stale.exists());
}

/// A pod of version 0.4.0, and one whose home was moved.
#[test]
fn up_again_records_the_home_that_the_pod_is_in() {
    let s = Setup::new();
    let (a, moved, b) = (a_home(&s), s.home("home-moved"), s.home("home-b"));
    s.created(&a, &["up"]);
    fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
    assert_eq!(s.json(&a, &["up"]).1["outcome"], "already_up");
    s.refused(&b, &["up"], &a);

    fs::rename(&a, &moved).unwrap();
    assert_eq!(s.json(&moved, &["up"]).1["outcome"], "already_up");
    s.refused(&b, &["up"], &moved);
    assert_eq!(s.json(&moved, &["down"]).1["outcome"], "clean");
}

fn link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    junction::create(target, link).unwrap();
}

/// A worktree that was moved has the mark of a pod with another id. In the same home that is no reason
/// to refuse, as before.
#[test]
fn another_spelling_of_the_home_is_the_same_home() {
    for spelled in ["relative", "with dots", "link", "case"] {
        let mut s = Setup::new();
        let home = s.home("Home \u{e9}");
        s.created(&home, &["up"]);
        let other = match spelled {
            "relative" => "Home \u{e9}".into(),
            "with dots" => s.home("main").join("..").join("Home \u{e9}"),
            "link" => {
                link(&home, &s.home("link"));
                s.home("link")
            }
            _ => s.home("HOME \u{e9}"),
        };
        if !s.base.join(&other).exists() {
            assert!(cfg!(target_os = "linux") && spelled == "case");
            continue;
        }
        let (old, new) = (s.worktree.clone(), s.home("moved"));
        let (from, to) = (old.to_str().unwrap(), new.to_str().unwrap());
        git(&s.home("main"), &["worktree", "move", from, to]);
        s.worktree = new;
        let up = s.created(&other, &["up"]);
        assert_eq!(up["warnings"], json!([]), "{spelled}");
        assert_eq!(s.json(&home, &["down"]).1["outcome"], "clean");
    }
}

/// The home is still there without it.
#[test]
fn a_home_is_recorded_without_the_links_that_lead_to_it() {
    let s = Setup::new();
    let (home, alias) = (a_home(&s), s.home("link"));
    fs::create_dir(&home).unwrap();
    link(&home, &alias);
    s.created(&alias, &["up"]);
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    s.refused(s.home("home-b"), &["up"], &home);
}

/// This home has a pod of an earlier worktree at the path. Its `down` would remove what is there now.
#[test]
fn down_is_not_advised_if_the_worktree_belongs_to_another_home() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.created(&b, &["up"]);
    s.remove_containers();
    let path = s.worktree.to_str().unwrap();
    git(&s.home("main"), &["worktree", "remove", "--force", path]);
    s.add_worktree();
    let (_, up) = s.json(&b, &["up"]);
    assert_eq!(up["error"]["code"], "down_first");
    s.created(&a, &["up"]);
    let (code, up) = s.json(&b, &["up"]);
    let error = &up["error"];
    assert_eq!((code, &error["code"]), (1, &json!("other_home")), "{up:#}");
    assert!(!error["hint"].as_str().unwrap().contains("branchpod down"));
    assert_eq!(s.json(&a, &["up"]).1["outcome"], "already_up");
}

/// Each home has locks of its own.
#[test]
fn only_one_of_two_homes_gets_the_worktree_at_the_same_time() {
    let s = Setup::new();
    let homes = [a_home(&s), s.home("home-b")];
    for round in 0..10 {
        let ups = homes.each_ref().map(|home| {
            let mut up = s.bp(home, &["up", "--json"]);
            up.stdout(Stdio::piped()).stderr(Stdio::piped());
            up.spawn().unwrap()
        });
        let documents: Vec<Value> = ups
            .into_iter()
            .map(|up| serde_json::from_slice(&up.wait_with_output().unwrap().stdout).unwrap())
            .collect();
        let won = documents.iter().position(|d| d["outcome"] == "created");
        let won = won.unwrap_or_else(|| panic!("{round}: {documents:#?}"));
        let lost = &documents[1 - won]["error"];
        assert_eq!(lost["code"], "other_home", "{round}: {lost:#}");
        assert_eq!(s.json(&homes[1 - won], &["down"]).1["outcome"], "no_pod");
        assert_eq!(s.containers().len(), 1);
        assert_eq!(s.json(&homes[won], &["down"]).1["outcome"], "clean");
    }
}
