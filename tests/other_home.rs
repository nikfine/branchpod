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
    /// The command fails if its "container" is there already, as `docker run --name` does. It can be
    /// neither started nor destroyed while there is a file `stuck`.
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
        self.configure();
    }

    fn configure(&self) {
        self.configure_with(&[("app", "bp")]);
    }

    /// Two containers. An `up` stops at the first name that is taken.
    fn configure_two(&self) {
        self.configure_with(&[("app", "bp"), ("db", "bp-db")]);
    }

    fn configure_with(&self, commands: &[(&str, &str)]) {
        let mut config = "version = 1\n[port.web]\nrange = [41000, 41999]\n".to_owned();
        for (name, container) in commands {
            config += &self.command(name, container);
        }
        fs::write(self.worktree.join("branchpod.toml"), config).unwrap();
    }

    fn command(&self, name: &str, container: &str) -> String {
        let script = |windows: &str, unix: &str| {
            let words = if cfg!(windows) {
                ["cmd", "/d", "/c", windows]
            } else {
                ["sh", "-c", unix, "sh"]
            };
            json!(words.map(|word| word.replace("bp-{{", &format!("{container}-{{{{"))))
        };
        let create = script(
            "if exist ..\\bp-{{pod.id}} (echo name taken 1>&2 & exit 1) else (echo data> ..\\bp-{{pod.id}})",
            "if [ -e ../bp-{{pod.id}} ]; then echo name taken >&2; exit 1; fi; echo data > ../bp-{{pod.id}}",
        );
        let destroy = script(
            "if exist ..\\stuck (exit 1) else if exist ..\\bp-{{pod.id}} del ..\\bp-{{pod.id}}",
            "[ ! -e ../stuck ] && rm -f ../bp-{{pod.id}}",
        );
        let start = script("if exist ..\\stuck exit 1", "[ ! -e ../stuck ]");
        format!(
            "[[command]]\nname = '{name}'\ncreate = {create}\nstart = {start}\ndestroy = {destroy}\n"
        )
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

    /// Refused, whatever the command, with its hint; neither the pods nor the worktree have changed.
    fn refused_and_unchanged(&self, home: &Path, args: &[&str], other: &Path) -> String {
        let state = || {
            let mut all = contents(&self.base);
            // Locks and logs of the commands themselves.
            all.retain(|path, _| {
                let own = |name: &str| path.starts_with(home.join(name));
                !own("runs") && !own("locks") && !own("reservations") && !own("failures")
            });
            all
        };
        let before = state();
        let (code, document) = self.json(home, args);
        let error = &document["error"];
        assert_eq!(
            (code, &error["code"]),
            (1, &json!("other_home")),
            "{document:#}"
        );
        let text = |key: &str| error[key].as_str().unwrap().to_owned();
        let other = other.to_str().unwrap();
        assert!(text("message").contains(other) && text("hint").contains(other));
        assert!(!text("hint").contains("branchpod down"), "{document:#}");
        let after = state();
        let changed: Vec<_> = after
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(v))
            .collect();
        assert!(
            changed.is_empty() && after.len() == before.len(),
            "{changed:?}"
        );
        text("hint")
    }

    /// Leaves nothing. If `other` may still have the pod that was there before, that is said once;
    /// otherwise there is no word about it.
    fn takes_over(&self, home: &Path, args: &[&str], other: Option<&Path>) {
        let up = self.created(home, args);
        match other {
            Some(other) => {
                assert_eq!(up["warnings"].as_array().unwrap().len(), 1, "{up:#}");
                warns_of(&up["warnings"][0], other);
            }
            None => assert_eq!(up["warnings"], json!([])),
        }
        let (_, up) = self.json(home, &["up"]);
        assert_eq!(
            (&up["outcome"], &up["warnings"]),
            (&json!("already_up"), &json!([]))
        );
        assert_eq!(self.json(home, &["down"]).1["outcome"], "clean");
        let left: Vec<_> = contents(&self.git_dir()).into_keys().collect();
        let ours = |path: &&PathBuf| path.to_str().unwrap().contains(".branchpod");
        assert_eq!(left.iter().find(ours), None);
    }

    /// Its worktree was removed without `down`, with its containers, and there is another one at the path.
    fn stale_pod(&self, home: &Path) {
        self.created(home, &["up"]);
        self.remove_containers();
        self.replace_worktree();
    }

    fn exec(&self, home: &Path) -> (bool, String) {
        let mut exec = self.bp(home, &["exec"]);
        let out = exec.args(["--", "git", "--version"]).output().unwrap();
        (out.status.success(), String::from_utf8(out.stderr).unwrap())
    }

    /// The result for the only pod.
    fn gc(&self, home: &Path) -> (i32, Value) {
        let mut gc = Command::new(env!("CARGO_BIN_EXE_branchpod"));
        let out = gc.args(["gc", "--json"]).env("BRANCHPOD_HOME", home);
        let out = out.current_dir(&self.base).output().unwrap();
        let mut document: Value = serde_json::from_slice(&out.stdout).unwrap();
        let pod = document["pods"].get_mut(0).map(Value::take);
        (out.status.code().unwrap(), pod.unwrap_or_default())
    }

    /// Does what `up` in `home` says until the pod is up. Whatever `down` it is, it has to come after a
    /// warning if it removes a container.
    fn follow(&self, home: &Path, other: &Path) -> Value {
        for _ in 0..5 {
            let (code, up) = self.json(home, &["up"]);
            if code == 0 {
                assert_eq!(up["outcome"], "created");
                return up;
            }
            let hint = up["error"]["hint"].as_str().unwrap();
            let (home, advice) = match up["error"]["code"].as_str().unwrap() {
                "other_home" => (other, "take that one down"),
                "incomplete" | "down_first" => (home, "branchpod down"),
                code => panic!("{code}: {up:#}"),
            };
            let (before, _) = hint.split_once(advice).expect(hint);
            let warned = before.contains("the mark of a") && before.contains("with their data");
            let (_, status) = self.json(home, &["status"]);
            if let Some(hint) = status["health"]["hint"].as_str() {
                let (before, _) = hint.split_once("branchpod down").expect(hint);
                assert_eq!(before.contains("the mark of a"), warned, "{hint}");
            }
            let there = self.containers().len();
            let (_, down) = self.json(home, &["down"]);
            assert_eq!(down["outcome"], "clean", "{down:#}");
            assert!(warned || self.containers().len() == there, "{up:#}");
        }
        panic!("not up after five times");
    }

    /// What is left of the mark: one that does not say where its pod is.
    fn has_a_mark_without_a_home(&self, git_dir: &Path) -> bool {
        assert!(!git_dir.join(".branchpod-home").exists());
        git_dir.join(".branchpod").exists()
    }

    fn replace_worktree(&self) {
        let path = self.worktree.to_str().unwrap();
        git(&self.home("main"), &["worktree", "remove", "--force", path]);
        self.add_worktree();
    }

    fn move_worktree(&mut self) {
        let new = self.home("moved");
        let (from, to) = (self.worktree.to_str().unwrap(), new.to_str().unwrap());
        git(&self.home("main"), &["worktree", "move", from, to]);
        self.worktree = new;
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

fn pod_dir(home: &Path) -> PathBuf {
    let mut pods = fs::read_dir(home.join("pods")).unwrap();
    pods.next().unwrap().unwrap().path()
}

/// `text` says that `home` may still have the pod whose mark was passed over.
fn warns_of(text: &Value, home: &Path) {
    let text = text.as_str().unwrap();
    assert!(text.contains("had the mark of another pod"), "{text}");
    assert!(text.contains(home.to_str().unwrap()), "{text}");
}

/// The same, before it advises `down`.
fn warns_before_down(hint: &Value, home: &Path) {
    let text = hint.as_str().unwrap();
    let (before, _) = text.split_once("branchpod down").expect(text);
    warns_of(&json!(before), home);
}

/// `hint` says what taking the other pod down may remove, before it advises that, and does not say of the
/// pod of this home what nobody knows.
fn warns_of_the_own_containers(hint: &str, made_over: &str) {
    let advice = ["take that one down", "that one was taken down"];
    let advice = advice.iter().find_map(|text| hint.find(text)).expect(hint);
    let before = &hint[..advice];
    assert!(before.contains(made_over), "{hint}");
    let which = ["this one", "the earlier one"];
    let removes = |which| {
        before.contains(&format!(
            "remove the containers of {which}, with their data"
        ))
    };
    assert!(which.into_iter().any(removes), "{hint}");
    assert!(!hint.contains("earlier worktree"), "{hint}");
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
    s.takes_over(&b, &["up"], None);
}

/// The home is there, and does not have the pod.
#[test]
fn a_pod_that_is_gone_does_not_keep_the_worktree() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.created(&a, &["up"]);
    s.remove_containers();
    fs::remove_dir_all(pod_dir(&a)).unwrap();
    s.takes_over(&b, &["up"], Some(&a));
}

/// The user has to say that the pod is gone. One that is found is never passed over.
#[test]
fn a_home_that_cannot_be_judged_keeps_the_worktree_until_the_user_says_otherwise() {
    type Break = fn(&Setup, &Path);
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
    let deleted: Break = |_, a| fs::remove_dir_all(a).unwrap();
    // Any command writes its log there.
    let used_since: Break = |s, a| {
        fs::remove_dir_all(a).unwrap();
        assert_eq!(s.json(a, &["status"]).1["pod"], Value::Null);
        assert!(a.exists());
    };
    let copy_deleted: Break = |s, a| {
        fs::rename(a, s.home("away")).unwrap();
        copy(&s.home("away"), a);
        assert_eq!(s.json(a, &["up"]).1["outcome"], "already_up");
        fs::remove_dir_all(a).unwrap();
    };
    let nothing: Break = |_, _| {};
    for (what, change) in [
        ("not mounted", not_mounted),
        ("another drive", another_drive),
        ("not mounted at the home", not_mounted_at_the_home),
        ("deleted", deleted),
        ("used since", used_since),
        ("a copy that was deleted", copy_deleted),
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
        s.takes_over(&b, &["up", "--replace-mark"], Some(&other));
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
    // The same for a file that is damaged, or much too long, of which only the start is read.
    for what in ["none", "of another mark", "damaged", "too long"] {
        let s = Setup::new();
        s.created(a_home(&s), &["up"]);
        let origin = s.git_dir().join(".branchpod-home");
        match what {
            "none" => fs::remove_file(origin).unwrap(),
            "of another mark" => {
                fs::write(s.git_dir().join(".branchpod"), "0123456789abcdef\n").unwrap();
            }
            "damaged" => fs::write(origin, "{").unwrap(),
            _ => {
                let text = " ".repeat(1 << 20) + &fs::read_to_string(&origin).unwrap();
                serde_json::from_str::<Value>(&text).unwrap();
                fs::write(origin, text).unwrap();
            }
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
    s.takes_over(&s.home("home-b"), &["up"], None);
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
        s.move_worktree();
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

/// The home itself was moved as well, or version 0.4.0 made the pod.
#[test]
fn a_worktree_that_was_moved_is_known_to_the_home_with_its_pod() {
    for moved_home in [true, false] {
        let mut s = Setup::new();
        fs::create_dir(s.home("drive")).unwrap();
        let old = s.home("drive").join("home");
        s.created(&old, &["up"]);
        let home = if moved_home {
            fs::rename(&old, s.home("home")).unwrap();
            fs::remove_dir(s.home("drive")).unwrap();
            s.home("home")
        } else {
            fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
            old
        };
        s.move_worktree();
        assert_eq!(s.created(&home, &["up"])["warnings"], json!([]));
    }
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap();
    for (path, bytes) in contents(from) {
        let copied = to.join(path.strip_prefix(from).unwrap());
        if path.is_dir() {
            fs::create_dir_all(copied).unwrap();
        } else {
            fs::create_dir_all(copied.parent().unwrap()).unwrap();
            fs::write(copied, bytes).unwrap();
        }
    }
}

/// With its `.git`, and so with the mark. The pods have different ids. One that was moved has it, too, but
/// then there is no other.
#[test]
fn a_copy_of_a_main_checkout_does_not_have_the_pod() {
    let mut s = Setup::new();
    let (a, b, main) = (a_home(&s), s.home("home-b"), s.home("main"));
    s.worktree = main.clone();
    s.configure();
    s.created(&a, &["up"]);
    s.worktree = s.home("copy");
    copy(&main, &s.worktree);
    assert_eq!(s.created(&b, &["up"])["warnings"], json!([]));
    assert_eq!(s.json(&b, &["down"]).1["outcome"], "clean");
    assert_eq!(s.containers().len(), 1);

    s.worktree = main.clone();
    assert_eq!(s.json(&a, &["up"]).1["outcome"], "already_up");
    s.worktree = s.home("main-moved");
    fs::rename(&main, &s.worktree).unwrap();
    s.refused(&b, &["up"], &a);
}

/// The state of a single home is lost: `up` goes on without the option. If nothing at all is left of it,
/// its drive may just not be mounted.
#[test]
fn a_lost_state_is_no_reason_to_refuse_in_the_same_home() {
    let s = Setup::new();
    let home = a_home(&s);
    s.created(&home, &["up"]);
    s.remove_containers();
    fs::remove_dir_all(pod_dir(&home)).unwrap();
    assert_eq!(s.created(&home, &["up"])["warnings"], json!([]));

    let containers = s.containers();
    fs::rename(&home, s.home("away")).unwrap();
    let (_, up) = s.json(&home, &["up"]);
    assert_eq!(up["error"]["code"], "incomplete", "{up:#}");
    warns_before_down(&up["error"]["hint"], &home);
    assert_eq!(s.containers(), containers);
    // Without it nobody would be asked to think of anything.
    fs::remove_dir_all(&home).unwrap();
    fs::rename(s.home("away"), &home).unwrap();
}

/// A home that has the pod of an earlier worktree at the path: its `down` would remove what is there now.
/// Whatever it says is followed, and in the end both homes are empty.
#[test]
fn a_pod_of_an_earlier_worktree_does_not_take_the_containers_of_another_home_along() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.stale_pod(&b);
    let (_, up) = s.json(&b, &["up"]);
    assert_eq!(up["error"]["code"], "down_first");
    s.created(&a, &["up"]);
    let (containers, pod) = (s.containers(), contents(&pod_dir(&b)));

    let up = s.refused_and_unchanged(&b, &["up"], &a);
    let down = s.refused_and_unchanged(&b, &["down"], &a);
    assert!(down.contains("of an earlier worktree"), "{down}");
    // The other pod has nothing of this one.
    assert!(!(up + &down).contains("made over"));
    let (ran, text) = s.exec(&b);
    assert!(!ran && text.contains(a.to_str().unwrap()), "{text}");
    assert!(!text.contains("branchpod down"), "{text}");
    assert!(contents(&pod_dir(&b)) == pod, "something has changed");
    assert_eq!(s.containers(), containers);
    assert!(s.exec(&a).0);

    // As it is told: first the other one, with its home.
    assert_eq!(s.json(&a, &["down"]).1["outcome"], "clean");
    assert_eq!(s.json(&b, &["down"]).1["outcome"], "clean");
    s.takes_over(&b, &["up"], None);
}

/// Of a pod of that kind that is not whole, `status` would advise `down`.
#[test]
fn status_does_not_advise_a_down_that_hits_another_home() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.created(&a, &["up"]);
    fs::rename(&a, s.home("away")).unwrap();
    fs::remove_file(s.git_dir().join(".branchpod")).unwrap();
    let (_, up) = s.json(&b, &["up"]);
    assert_eq!(up["error"]["code"], "incomplete");
    let hint = |home: &Path| {
        let (code, status) = s.json(home, &["status"]);
        assert_eq!(code, 4, "{status:#}");
        status["health"]["hint"].as_str().unwrap().to_owned()
    };
    assert!(hint(&b).contains("`branchpod down "));
    s.remove_containers();
    s.replace_worktree();
    s.created(&a, &["up"]);
    let text = hint(&b);
    assert!(text.contains(a.to_str().unwrap()), "{text}");
    assert!(!text.contains("branchpod down"), "{text}");
    // The next one here is of a version that does not say where it is.
    fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
    let text = hint(&b);
    let (before, _) = text.split_once("branchpod down").unwrap();
    assert!(
        before.contains("If you use another BRANCHPOD_HOME"),
        "{text}"
    );
}

/// `gc` and `down` when the directory is gone, but not what git has of it.
#[test]
fn a_missing_worktree_is_left_to_the_home_whose_pod_came_last() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.stale_pod(&b);
    s.created(&a, &["up"]);
    let containers = s.containers();
    fs::remove_dir_all(&s.worktree).unwrap();
    let (code, pod) = s.gc(&b);
    assert_eq!((code, &pod["outcome"]), (1, &json!("failed")), "{pod:#}");
    let error = &pod["error"];
    assert_eq!(error["code"], "other_home");
    let hint = error["hint"].as_str().unwrap();
    assert!(hint.contains(a.to_str().unwrap()), "{hint}");
    assert!(!hint.contains("branchpod down"), "{hint}");
    s.refused_and_unchanged(&b, &["down"], &a);

    // Nobody can run `up` there to take the mark away.
    fs::rename(&a, s.home("away")).unwrap();
    let down = s.refused_and_unchanged(&b, &["down"], &a);
    let (_, pod) = s.gc(&b);
    for hint in [&down, pod["error"]["hint"].as_str().unwrap()] {
        assert!(hint.contains("`git worktree prune`"), "{hint}");
        assert!(!hint.contains("--replace-mark"), "{hint}");
    }
    fs::rename(s.home("away"), &a).unwrap();
    assert_eq!(s.containers(), containers);

    for home in [&a, &b] {
        let (code, pod) = s.gc(home);
        assert_eq!((code, &pod["outcome"]), (0, &json!("clean")), "{pod:#}");
    }
    assert!(s.containers().is_empty());
}

/// The git directory of a worktree that is gone goes to one with the same name elsewhere, whose
/// containers have other names.
#[test]
fn gc_does_not_mind_the_pod_of_a_worktree_at_another_path() {
    let mut s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.created(&b, &["up"]);
    let old = s.containers();
    let path = s.worktree.to_str().unwrap();
    git(&s.home("main"), &["worktree", "remove", "--force", path]);
    fs::create_dir(s.home("elsewhere")).unwrap();
    s.worktree = s.home("elsewhere").join(s.worktree.file_name().unwrap());
    s.add_worktree();
    s.created(&a, &["up"]);
    let mut gc = Command::new(env!("CARGO_BIN_EXE_branchpod"));
    let gc = gc.arg("gc").env("BRANCHPOD_HOME", &b);
    let out = gc.current_dir(&s.base).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!old[0].exists());
    assert_eq!(s.json(&a, &["up"]).1["outcome"], "already_up");
}

/// The drive with the home is away. Its containers are not, so their names are taken: whoever is told to
/// run `down` is told of that home each time, before.
#[test]
fn a_down_after_replace_mark_is_never_advised_without_a_caution() {
    let s = Setup::new();
    let drive = s.home("drive");
    fs::create_dir(&drive).unwrap();
    let (a, b) = (drive.join("home-a"), s.home("home-b"));
    s.created(&a, &["up"]);
    let containers = s.containers();
    fs::rename(&drive, s.home("away")).unwrap();
    s.refused(&b, &["up"], &a);

    let (_, up) = s.json(&b, &["up", "--replace-mark"]);
    assert_eq!(up["error"]["code"], "incomplete", "{up:#}");
    warns_before_down(&up["error"]["hint"], &a);
    let later = || {
        for args in [&["up"][..], &["up", "--replace-mark"]] {
            let (_, up) = s.json(&b, args);
            assert_eq!(up["error"]["code"], "down_first", "{up:#}");
            warns_before_down(&up["error"]["hint"], &a);
        }
        let (code, status) = s.json(&b, &["status"]);
        assert_eq!(code, 4);
        warns_before_down(&status["health"]["hint"], &a);
    };
    later();

    // As if it was killed before it recorded anything: the next one starts anew.
    fs::remove_file(pod_dir(&b).join("ledger.jsonl")).unwrap();
    let (_, up) = s.json(&b, &["up"]);
    assert_eq!(up["error"]["code"], "incomplete", "{up:#}");
    warns_before_down(&up["error"]["hint"], &a);
    later();
    assert_eq!(s.containers(), containers);

    fs::write(s.home("stuck"), "").unwrap();
    let (code, down) = s.json(&b, &["down"]);
    assert_eq!((code, &down["outcome"]), (3, &json!("left")));
    warns_before_down(&down["hint"], &a);

    // The drive is back: now it is the other home whose `down` would hit the pod of somebody else.
    fs::rename(s.home("away"), &drive).unwrap();
    s.refused_and_unchanged(&a, &["down"], &b);
}

/// The first home still has its pod, whose mark the second one has replaced. What the first one advises is
/// followed: the `down` of the second pod removes the containers of the first, so that has to be said before.
#[test]
fn the_home_whose_mark_was_replaced_is_told_what_the_other_down_removes() {
    let made_over = "was made over the mark of an earlier one, perhaps the one of this home";
    let may_be_over = "may have been made over the one of this home";
    for (way, says) in [
        ("0.4.0", made_over),
        ("the drive was away", made_over),
        ("0.1.0", may_be_over),
    ] {
        let s = Setup::new();
        let (a, b) = (a_home(&s), s.home("home-b"));
        s.created(&a, &["up"]);
        let containers = s.containers();
        let meta = pod_dir(&a).join("pod.json");
        let change = |key: &str, value: Value| {
            let mut pod: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
            pod[key] = value;
            fs::write(&meta, pod.to_string()).unwrap();
        };
        let args: &[&str] = match way {
            "0.4.0" => {
                fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
                &["up"]
            }
            "0.1.0" => {
                fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
                fs::remove_file(s.git_dir().join(".branchpod")).unwrap();
                change("mark", Value::Null);
                &["up"]
            }
            _ => {
                fs::rename(&a, s.home("away")).unwrap();
                &["up", "--replace-mark"]
            }
        };
        // The name is taken.
        let (_, up) = s.json(&b, args);
        assert_eq!(up["error"]["code"], "incomplete", "{way}: {up:#}");
        if s.home("away").exists() {
            fs::rename(s.home("away"), &a).unwrap();
        }
        let (code, status) = s.json(&a, &["status"]);
        assert_eq!((code, &status["health"]["state"]), (0, &json!("healthy")));

        for command in ["up", "down"] {
            let hint = s.refused_and_unchanged(&a, &[command], &b);
            warns_of_the_own_containers(&hint, says);
        }
        let (ran, text) = s.exec(&a);
        assert!(!ran);
        warns_of_the_own_containers(&text, says);
        change("unfinished", json!("down"));
        let (code, status) = s.json(&a, &["status"]);
        assert_eq!(code, 4, "{status:#}");
        warns_of_the_own_containers(status["health"]["hint"].as_str().unwrap(), says);
        // The other home is out of reach now, so nobody can tell.
        fs::rename(&b, s.home("away")).unwrap();
        let hint = s.refused_and_unchanged(&a, &["down"], &b);
        warns_of_the_own_containers(&hint, may_be_over);
        fs::rename(s.home("away"), &b).unwrap();
        // Without a mark on record there is no place to look at once the worktree is gone.
        if way != "0.1.0" {
            fs::rename(&s.worktree, s.home("away")).unwrap();
            let (code, pod) = s.gc(&a);
            assert_eq!((code, &pod["error"]["code"]), (1, &json!("other_home")));
            warns_of_the_own_containers(pod["error"]["hint"].as_str().unwrap(), says);
            fs::rename(s.home("away"), &s.worktree).unwrap();
        }
        assert_eq!(s.containers(), containers, "{way}");

        assert_eq!(s.json(&b, &["down"]).1["outcome"], "clean");
        assert!(s.containers().is_empty(), "{way}: this is what it is about");
        let left = s.has_a_mark_without_a_home(&s.git_dir());
        assert_eq!(left, says == made_over, "{way}");
        assert_eq!(s.json(&a, &["down"]).1["outcome"], "clean");
        // Nobody can tell that nothing is left. That is said once.
        let up = s.created(&a, &["up"]);
        assert_eq!(up["warnings"].as_array().unwrap().len(), usize::from(left));
        assert_eq!(s.json(&a, &["down"]).1["outcome"], "clean");
        s.takes_over(&a, &["up"], None);
    }
}

/// The first `down` removes only the container whose name stopped `up`. The next `up` stops at the other one,
/// and its `down` is to come after a warning as well.
#[test]
fn every_down_that_removes_a_container_of_the_first_home_comes_after_a_warning() {
    for (way, in_a) in [
        ("0.4.0", false),
        ("0.4.0", true),
        ("the drive is away", false),
        ("the drive was away", false),
        ("the drive was away", true),
        ("the second home has an older pod", false),
    ] {
        let s = Setup::new();
        let (a, b) = (a_home(&s), s.home("home-b"));
        let older = way == "the second home has an older pod";
        if older {
            // Of the first container alone.
            s.stale_pod(&b);
        }
        s.configure_two();
        s.created(&a, &["up"]);
        assert_eq!(s.containers().len(), 2);
        let mut args = vec!["up"];
        if way == "0.4.0" {
            fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
        } else {
            fs::rename(&a, s.home("away")).unwrap();
            args.push("--replace-mark");
        }
        let (_, up) = s.json(&b, &args);
        let code = if older { "down_first" } else { "incomplete" };
        assert_eq!(up["error"]["code"], code, "{way}: {up:#}");
        assert_eq!(s.containers().len(), 2);
        if way == "the drive was away" {
            fs::rename(s.home("away"), &a).unwrap();
        }

        let (home, other) = if in_a { (&a, &b) } else { (&b, &a) };
        let up = s.follow(home, other);
        // One too many, and the pod that is up ends it.
        assert_eq!(up["warnings"].as_array().unwrap().len(), 1, "{way}: {up:#}");
        assert_eq!(s.containers().len(), 2);
        assert_eq!(s.json(home, &["down"]).1["outcome"], "clean");
        s.takes_over(home, &["up"], None);
    }
}

/// What is left of the mark is in nobody's way.
#[test]
fn a_mark_that_was_left_goes_with_the_worktree() {
    for how in ["remove", "gc and prune", "down again"] {
        let s = Setup::new();
        let (a, b) = (a_home(&s), s.home("home-b"));
        s.created(&a, &["up"]);
        fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
        assert_eq!(s.json(&b, &["up"]).1["error"]["code"], "incomplete");
        let (git_dir, main) = (s.git_dir(), s.home("main"));
        match how {
            "remove" => {
                assert_eq!(s.json(&b, &["down"]).1["outcome"], "clean");
                assert!(s.has_a_mark_without_a_home(&git_dir));
                fs::remove_file(s.worktree.join("branchpod.toml")).unwrap();
                let path = s.worktree.to_str().unwrap();
                git(&main, &["worktree", "remove", path]);
            }
            "gc and prune" => {
                fs::remove_dir_all(&s.worktree).unwrap();
                for outcome in [json!("clean"), Value::Null] {
                    let (code, pod) = s.gc(&b);
                    assert_eq!((code, &pod["outcome"]), (0, &outcome), "{pod:#}");
                    assert!(s.has_a_mark_without_a_home(&git_dir));
                }
                git(&main, &["worktree", "prune"]);
            }
            _ => {
                // Killed before the record of the pod was gone, and run again.
                let pod = pod_dir(&b);
                copy(&pod, &s.home("record"));
                for outcome in ["clean", "clean", "no_pod"] {
                    let (code, down) = s.json(&b, &["down"]);
                    assert_eq!((code, &down["outcome"]), (0, &json!(outcome)));
                    assert!(s.has_a_mark_without_a_home(&git_dir));
                    if s.home("record").exists() {
                        fs::rename(s.home("record"), &pod).unwrap();
                    }
                }
                continue;
            }
        }
        assert!(!git_dir.exists(), "{how}");
        s.add_worktree();
        s.takes_over(&b, &["up"], None);
    }
}

/// With one home as well: whose containers there are cannot be told.
#[test]
fn a_mark_that_cannot_be_read_stops_down_with_a_hint() {
    let s = Setup::new();
    let home = a_home(&s);
    s.created(&home, &["up"]);
    let (containers, mark) = (s.containers(), s.git_dir().join(".branchpod"));
    #[cfg(unix)]
    {
        fs::rename(&mark, s.home("mark")).unwrap();
        link(&mark, &mark);
    }
    #[cfg(windows)]
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options.read(true).share_mode(0).open(&mark).unwrap()
    };
    let (code, down) = s.json(&home, &["down"]);
    assert_eq!((code, &down["error"]["code"]), (1, &json!("failed")));
    let text = |key: &str| down["error"][key].as_str().unwrap();
    assert!(text("message").starts_with("nothing was removed"));
    assert!(text("message").contains("cannot read"), "{down:#}");
    assert!(text("hint").contains("run it again"), "{down:#}");
    assert_eq!(s.containers(), containers);
    #[cfg(unix)]
    fs::rename(s.home("mark"), &mark).unwrap();
    #[cfg(windows)]
    drop(held);
    assert_eq!(s.json(&home, &["down"]).1["outcome"], "clean");
}

/// Of version 0.4.0. That a record of some other pod cannot be read says nothing about this one.
#[test]
fn a_damaged_record_of_another_pod_is_no_reason_for_a_caution() {
    let s = Setup::new();
    let home = a_home(&s);
    s.created(&home, &["up"]);
    fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
    let other = home.join("pods").join("other-00000000");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("pod.json"), "{").unwrap();
    let config = s.worktree.join("branchpod.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("41999", "41998")).unwrap();
    let (_, up) = s.json(&home, &["up"]);
    assert_eq!(up["error"]["code"], "down_first", "{up:#}");
    let hint = up["error"]["hint"].as_str().unwrap();
    assert!(hint.starts_with("take the pod down first"), "{hint}");
}

/// The pod is whole, and only later something is wrong.
#[test]
fn the_caution_stays_with_a_pod_that_is_up() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.created(&a, &["up"]);
    s.remove_containers();
    fs::remove_dir_all(&a).unwrap();
    s.created(&b, &["up", "--replace-mark"]);
    let (code, status) = s.json(&b, &["status"]);
    assert_eq!((code, &status["health"]["hint"]), (0, &Value::Null));

    fs::write(s.home("stuck"), "").unwrap();
    let (_, up) = s.json(&b, &["up"]);
    let message = &up["error"]["message"];
    assert!(message.as_str().unwrap().contains("not up again"));
    assert!(!message.as_str().unwrap().contains("branchpod down"));
    warns_of(message, &a);

    let config = s.worktree.join("branchpod.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("41999", "41998")).unwrap();
    let (_, up) = s.json(&b, &["up"]);
    assert_eq!(up["error"]["code"], "down_first");
    warns_before_down(&up["error"]["hint"], &a);
}

/// Both at once: this home has a pod of an earlier worktree, and the other one cannot be judged.
#[test]
fn replace_mark_makes_way_for_the_down_that_has_to_come_first() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.stale_pod(&b);
    s.created(&a, &["up"]);
    let containers = s.containers();
    s.refused_and_unchanged(&b, &["up", "--replace-mark"], &a);
    fs::rename(&a, s.home("away")).unwrap();

    s.refused_and_unchanged(&b, &["up"], &a);
    let hint = s.refused_and_unchanged(&b, &["down"], &a);
    assert!(hint.contains("branchpod up --replace-mark "), "{hint}");
    warns_of_the_own_containers(&hint, "may have been made over the one of this home");
    let (_, up) = s.json(&b, &["up", "--replace-mark"]);
    assert_eq!(up["error"]["code"], "down_first", "{up:#}");
    warns_before_down(&up["error"]["hint"], &a);
    assert_eq!(s.containers(), containers);
    let (_, status) = s.json(&b, &["status"]);
    assert_eq!(status["health"]["state"], "healthy");
    // Not gone after all.
    fs::rename(s.home("away"), &a).unwrap();
    s.refused_and_unchanged(&b, &["down"], &a);
    assert_eq!(s.json(&a, &["up"]).1["outcome"], "already_up");
    fs::rename(&a, s.home("away")).unwrap();
    s.refused_and_unchanged(&b, &["down"], &a);
    let (_, up) = s.json(&b, &["up", "--replace-mark"]);
    assert_eq!(up["error"]["code"], "down_first", "{up:#}");

    assert_eq!(s.json(&b, &["down"]).1["outcome"], "clean");
    // Without the option, which the user has given already.
    s.takes_over(&b, &["up"], Some(&a));
    s.takes_over(&b, &["up"], None);
}

/// This home has the pod of an earlier worktree, and version 0.4.0 made the one that is there now.
#[test]
fn down_first_warns_of_a_mark_without_a_home() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.stale_pod(&b);
    s.created(&a, &["up"]);
    fs::remove_file(s.git_dir().join(".branchpod-home")).unwrap();
    let (_, up) = s.json(&b, &["up"]);
    assert_eq!(up["error"]["code"], "down_first");
    let hint = up["error"]["hint"].as_str().unwrap();
    let (before, _) = hint.split_once("branchpod down").unwrap();
    assert!(
        before.contains("If you use another BRANCHPOD_HOME"),
        "{hint}"
    );
}

/// Not even what an earlier `down` could not remove.
#[test]
fn nothing_is_touched_before_the_mark_is_looked_at() {
    let s = Setup::new();
    let (a, b) = (a_home(&s), s.home("home-b"));
    s.created(&a, &["up"]);
    let id = pod_dir(&a).file_name().unwrap().to_owned();
    let outputs = b.join("pods").join(id).join("outputs");
    fs::create_dir_all(&outputs).unwrap();
    fs::write(outputs.join("app"), "x").unwrap();
    s.refused(&b, &["up"], &a);
    assert!(outputs.join("app").exists());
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
