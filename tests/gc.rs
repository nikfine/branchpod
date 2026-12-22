//! `gc` always runs against a private, synthetic home.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn bp(home: &Path, args: &[&str], code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_branchpod"))
        .env("BRANCHPOD_HOME", home)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["schema"], 1);
    doc
}

/// Use up to obtain an authentic id, mark and ledger. Move the directory out of sight.
fn gone(home: &Path, root: &Path) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        root.join("branchpod.toml"),
        r#"version = 1
[[command]]
name = "example"
create = ["git", "--version"]
destroy = ["git", "--version"]
"#,
    )
    .unwrap();
    let doc = bp(home, &["up", root.to_str().unwrap()], 0);
    fs::rename(root, root.with_extension("old")).unwrap();
    home.join("pods").join(doc["pod"]["id"].as_str().unwrap())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn service_gc_reports_separately_and_never_kills_a_reused_group() {
    use std::os::unix::process::CommandExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("occupied");
    let home = tmp.path().join("home");
    let pod = gone(&home, &root);
    fs::rename(root.with_extension("old"), &root).unwrap();
    let id = pod.file_name().unwrap().to_str().unwrap();
    let path = pod.join("ledger.jsonl");
    let mut text = fs::read_to_string(&path).unwrap();
    // The test process has reused the supervisor pid. A prior boot is
    // sufficient to retire a service, but a missing boot is not.
    let sup = json!({"endpoint":"unused", "process":{"pid":std::process::id(), "start":u64::MAX}});
    let mut child = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut data =
        json!({"run":["sleep"], "cwd":root, "process":{"pid":child.id(), "start":u64::MAX}});
    let mut add = |kind, name, data: Value| {
        let entry = json!({"v":1,"ts_ms":0,"op":"created","kind":kind,"name":name,"data":data});
        text.push_str(&format!("{entry}\n"));
    };
    add("supervisor", "supervisor", sup);
    add("service", "unknown", data.clone());
    data["boot"] = json!("previous-boot");
    add("service", "old", data.clone());
    #[cfg(target_os = "linux")]
    {
        data["boot"] = json!(
            fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .unwrap()
                .trim()
        );
        add("service", "foreign", data);
    }
    fs::write(&path, text).unwrap();
    let lock = lock_pod(&home, &pod);
    assert_eq!(
        bp(&home, &["gc"], 0)["service_gc"],
        json!([{"id":id,"outcome":"busy"}])
    );
    drop(lock);
    let doc = bp(&home, &["gc"], 3);
    assert_eq!(doc["pods"], json!([]));
    let results = &doc["service_gc"];
    assert_eq!(results[0]["outcome"], "left");
    assert_eq!(
        results[1],
        json!({"id":id,"name":"old","outcome":"destroyed"})
    );
    #[cfg(target_os = "linux")]
    assert_eq!(results[2]["outcome"], "left");
    let after = fs::read(&path).unwrap();
    bp(&home, &["gc"], 3);
    assert_eq!(fs::read(&path).unwrap(), after);
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_service_append_preserves_earlier_results_and_stops_this_ledger() {
    use std::os::unix::process::CommandExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("occupied");
    let home = tmp.path().join("home");
    let pod = gone(&home, &root);
    fs::rename(root.with_extension("old"), &root).unwrap();
    let path = pod.join("ledger.jsonl");
    let mut text = fs::read_to_string(&path).unwrap();
    let process = json!({"pid":std::process::id(), "start":u64::MAX});
    let mut add = |kind, name, data: Value| {
        let entry = json!({"v":1,"ts_ms":0,"op":"created","kind":kind,"name":name,"data":data});
        text.push_str(&format!("{entry}\n"));
    };
    add(
        "supervisor",
        "supervisor",
        json!({"endpoint":"unused","process":process}),
    );
    for name in ["first", "second", "third"] {
        let arg = if name == "second" {
            "x".repeat(4096)
        } else {
            String::new()
        };
        add(
            "service",
            name,
            json!({"run":["test",arg],"cwd":"/","process":process,"boot":"previous-boot"}),
        );
    }
    fs::write(&path, &text).unwrap();
    // Enough room for the first plan, but only part of the second. Limit
    // only this child; SIGXFSZ ignored turns the short write into EFBIG.
    let limit = text.len() as libc::rlim_t + 1024;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_branchpod"));
    cmd.env("BRANCHPOD_HOME", &home).args(["gc", "--json"]);
    // SAFETY: only signal disposition and rlimit syscalls before exec.
    unsafe {
        cmd.pre_exec(move || {
            let size = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                || libc::setrlimit(libc::RLIMIT_FSIZE, &size) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let results = doc["service_gc"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["name"], "first");
    assert_eq!(results[0]["outcome"], "destroyed");
    assert_eq!(results[1]["name"], "second");
    assert_eq!(results[1]["outcome"], "failed");
    assert!(results[1]["error"].is_object());
    let retry = bp(&home, &["gc"], 0);
    let results = retry["service_gc"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["name"], "second");
    assert_eq!(results[1]["name"], "third");
    assert_eq!(bp(&home, &["gc"], 0), json!({"schema":1,"pods":[]}));
}

#[test]
fn sweeps_only_missing_pod_directories_and_retries_busy_owners() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let pods = home.join("pods");
    let file = home.join("ports.json");
    let busy = "busy-12345678";
    let gone = "gone-12345678";
    let partial = "partial-12345678";
    let registry = json!({"v":1,"ports":{
        "20000":{"pod":gone,"name":"web"},
        "20001":{"pod":partial,"name":"web"},
        "20002":{"pod":busy,"name":"web"},
        "20003":{"pod":gone,"name":"api"}
    }});
    fs::write(&file, registry.to_string()).unwrap();
    // Missing the entire parent is not evidence that every owner is gone.
    assert_eq!(bp(home, &["gc"], 1)["port_gc"][0]["outcome"], "failed");
    assert_eq!(fs::read_to_string(&file).unwrap(), registry.to_string());
    fs::create_dir_all(pods.join(partial)).unwrap();
    fs::create_dir_all(home.join("locks")).unwrap();
    fs::write(home.join("locks").join(format!("{busy}.lock")), "").unwrap();
    let lock = lock_pod(home, &pods.join(busy));
    let doc = bp(home, &["gc"], 0);
    assert_eq!(doc["pods"], json!([]));
    assert_eq!(
        doc["port_gc"],
        json!([
            {"id":busy,"outcome":"busy"},
            {"id":gone,"outcome":"released","ports":[20000,20003]}
        ])
    );
    drop(lock);
    assert_eq!(
        bp(home, &["gc"], 0)["port_gc"],
        json!([
            {"id":busy,"outcome":"released","ports":[20002]}
        ])
    );
    assert_eq!(bp(home, &["gc"], 0), json!({"schema":1,"pods":[]}));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
        json!({"v":1,"ports":{"20001":{"pod":partial,"name":"web"}}})
    );
}

#[test]
fn a_broken_pod_does_not_hide_unrelated_orphans_or_lose_its_ports() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("live");
    let live = gone(&home, &root);
    fs::rename(root.with_extension("old"), root).unwrap();
    let broken = gone(&home, &tmp.path().join("broken"));
    fs::write(broken.join("pod.json"), "{").unwrap();
    let file = home.join("ports.json");
    let mut registry = json!({"v":1,"ports":{
        "20000":{"pod":live.file_name().unwrap().to_str().unwrap(),"name":"web"},
        "20001":{"pod":broken.file_name().unwrap().to_str().unwrap(),"name":"web"},
        "20002":{"pod":"gone-12345678","name":"web"}
    }});
    fs::write(&file, registry.to_string()).unwrap();
    let doc = bp(&home, &["gc"], 1);
    assert_eq!(doc["pods"].as_array().unwrap().len(), 1);
    assert_eq!(doc["pods"][0]["outcome"], "failed");
    assert_eq!(
        doc["port_gc"],
        json!([
            {"id":"gone-12345678","outcome":"released","ports":[20002]}
        ])
    );
    registry["ports"].as_object_mut().unwrap().remove("20002");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
        registry
    );
}

const ORPHAN: &str = r#"{"v":1,"ports":{"20000":{"pod":"a-12345678","name":"web"}}}"#;

#[test]
fn a_redirected_locks_directory_cannot_lose_a_foreign_holder() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let other = tmp.path().join("other");
    fs::create_dir_all(home.join("pods")).unwrap();
    fs::create_dir(&other).unwrap();
    let holder = other.join("a-12345678.holder");
    fs::write(&holder, "foreign").unwrap();
    fs::write(home.join("ports.json"), ORPHAN).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other, home.join("locks")).unwrap();
    #[cfg(windows)]
    junction::create(&other, home.join("locks")).unwrap();
    assert_eq!(bp(&home, &["gc"], 1)["port_gc"][0]["outcome"], "failed");
    assert_eq!(fs::read_to_string(holder).unwrap(), "foreign");
    assert!(!other.join("a-12345678.lock").exists());
    assert_eq!(fs::read_to_string(home.join("ports.json")).unwrap(), ORPHAN);
}

#[cfg(unix)]
#[test]
fn lock_fifos_and_symlinks_are_rejected_without_waiting_for_a_reader() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    for path in ["ports.lock", "locks/a-12345678.lock"] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join("pods")).unwrap();
        fs::create_dir(home.join("locks")).unwrap();
        let file = home.join("ports.json");
        fs::write(&file, ORPHAN).unwrap();
        let lock = home.join(path);
        assert!(
            Command::new("mkfifo")
                .arg(&lock)
                .status()
                .unwrap()
                .success()
        );
        let mut child = Command::new(env!("CARGO_BIN_EXE_branchpod"))
            .env("BRANCHPOD_HOME", home)
            .args(["gc", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("gc blocked opening {path}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(fs::read_to_string(&file).unwrap(), ORPHAN);
        fs::remove_file(&lock).unwrap();
        fs::write(home.join("target"), "").unwrap();
        std::os::unix::fs::symlink(home.join("target"), &lock).unwrap();
        assert_eq!(bp(home, &["gc"], 1)["port_gc"][0]["outcome"], "failed");
        assert_eq!(fs::read_to_string(file).unwrap(), ORPHAN);
    }
}

#[test]
fn sweep_never_repairs_or_replaces_an_ambiguous_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("pods")).unwrap();
    let file = home.join("ports.json");
    for data in [
        "{",
        r#"{"v":2,"ports":{}}"#,
        r#"[1,{"20000":{"pod":"a-12345678","name":"web"}}]"#,
        r#"{"v":1,"ports":{"20000":["a-12345678","web"]}}"#,
        r#"{"v":1,"ports":{"20000":{"pod":"a-12345678","name":"web","name":"api"}}}"#,
        r#"{"v":1,"ports":{"20000":{"pod":"../bad-12345678","name":"web"}}}"#,
        r#"{"v":1,"ports":{"20000":{"pod":"a-12345678","name":"web","extra":1}}}"#,
        r#"{"v":1,"ports":{"20000":{"pod":"a-12345678","name":"web"},"20000":{"pod":"b-12345678","name":"web"}}}"#,
    ] {
        fs::write(&file, data).unwrap();
        let doc = bp(home, &["gc"], 1);
        assert_eq!(doc["port_gc"][0]["outcome"], "failed");
        assert_eq!(fs::read_to_string(&file).unwrap(), data);
        assert!(!home.join("ports.json.corrupt").exists());
    }
    let data = r#"{"v":1,"ports":{"20000":{"pod":"a-12345678","name":"web"}}}"#;
    fs::write(&file, data).unwrap();
    fs::hard_link(&file, home.join("other")).unwrap();
    assert_eq!(bp(home, &["gc"], 1)["port_gc"][0]["outcome"], "failed");
    assert_eq!(fs::read_to_string(&file).unwrap(), data);
    #[cfg(unix)]
    {
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(home.join("other"), &file).unwrap();
        assert_eq!(bp(home, &["gc"], 1)["port_gc"][0]["outcome"], "failed");
        assert!(file.is_symlink());
        assert_eq!(fs::read_to_string(file).unwrap(), data);
    }
}

#[test]
fn skips_busy_and_occupied_paths_and_retries_only_what_is_left() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let home = base.join("home");
    assert_eq!(bp(&home, &["gc"], 0)["pods"], json!([]));
    let busy = gone(&home, &base.join("busy"));
    let lock = lock_pod(&home, &busy);
    let free = gone(&home, &base.join("free"));
    let root = base.join("occupied");
    let occupied = gone(&home, &root);
    fs::create_dir(&root).unwrap();
    let doc = bp(&home, &["gc"], 0);
    assert_eq!(doc["pods"].as_array().unwrap().len(), 2);
    assert_eq!(doc["pods"][0]["outcome"], "busy");
    assert_eq!(doc["pods"][1]["outcome"], "clean");
    assert_eq!(doc["pods"][1]["resources"][0]["outcome"], "destroyed");
    assert!(!free.exists());
    assert!(busy.exists() && occupied.exists());
    drop(lock);
    fs::remove_dir(&root).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("missing", &root).unwrap();
    #[cfg(windows)]
    fs::write(&root, "new").unwrap();
    assert_eq!(bp(&home, &["gc"], 0)["pods"][0]["outcome"], "clean");
    assert_eq!(bp(&home, &["gc"], 0)["pods"], json!([]));
    assert!(occupied.exists());
    assert_eq!(fs::read_dir(home.join("history")).unwrap().count(), 2);
}

#[test]
fn failures_do_not_hide_other_pods_and_take_priority_over_leftovers() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let home = base.join("home");
    let bad = gone(&home, &base.join("bad"));
    fs::write(bad.join("pod.json"), "{").unwrap();
    let left = gone(&home, &base.join("left"));
    let event = json!({"v":1,"ts_ms":1,"kind":"service","name":"broken","op":"intent","data":null});
    fs::write(left.join("ledger.jsonl"), format!("{event}\n")).unwrap();
    let missing = gone(&home, &base.join("mount/root"));
    fs::rename(base.join("mount"), base.join("offline")).unwrap();
    let good = gone(&home, &base.join("working"));
    let doc = bp(&home, &["gc"], 1);
    let outcomes: Vec<_> = doc["pods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["failed", "left", "failed", "clean"]);
    assert!(bad.exists() && left.exists() && missing.exists());
    assert!(!good.exists());
    fs::rename(bad, base.join("invalid")).unwrap();
    fs::rename(base.join("offline"), base.join("mount")).unwrap();
    assert_eq!(bp(&home, &["gc"], 3)["pods"][0]["outcome"], "left");
}

fn lock_pod(home: &Path, pod: &Path) -> fs::File {
    let lock = fs::File::open(
        home.join("locks")
            .join(pod.file_name().unwrap())
            .with_extension("lock"),
    )
    .unwrap();
    lock.lock().unwrap();
    lock
}

#[test]
fn a_busy_pod_is_not_an_error_even_when_its_parent_is_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let home = base.join("home");
    let pod = gone(&home, &base.join("mount/root"));
    let lock = lock_pod(&home, &pod);
    fs::rename(base.join("mount"), base.join("offline")).unwrap();
    assert_eq!(bp(&home, &["gc"], 0)["pods"][0]["outcome"], "busy");
    drop(lock);
    assert_eq!(bp(&home, &["gc"], 1)["pods"][0]["outcome"], "failed");
    assert!(pod.exists());
}

#[test]
fn a_ledger_without_metadata_is_reported_but_never_used() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let pod = gone(&home, &tmp.path().join("gone"));
    let ledger = pod.join("ledger.jsonl");
    let original = fs::read(&ledger).unwrap();
    fs::remove_file(pod.join("pod.json")).unwrap();
    let lock = lock_pod(&home, &pod);
    assert_eq!(bp(&home, &["gc"], 0)["pods"][0]["outcome"], "busy");
    drop(lock);
    let doc = bp(&home, &["gc"], 1);
    assert_eq!(doc["pods"][0]["outcome"], "failed");
    assert_eq!(fs::read(ledger).unwrap(), original);
}

#[test]
fn incompatible_last_record_stops_gc_before_teardown() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let pod = gone(&home, &tmp.path().join("gone"));
    let ledger = pod.join("ledger.jsonl");
    let original = fs::read_to_string(&ledger).unwrap();
    for (v, kind, op) in [
        (1, "unknown", "intent"),
        (1, "command", "unknown"),
        (2, "unknown", "unknown"),
    ] {
        let last = json!({"v":v,"ts_ms":1,"kind":kind,"name":"next","op":op});
        let text = format!("{original}{last}\n");
        fs::write(&ledger, &text).unwrap();
        assert_eq!(bp(&home, &["gc"], 1)["pods"][0]["outcome"], "failed");
        assert_eq!(fs::read_to_string(&ledger).unwrap(), text);
    }
}

#[test]
fn a_link_at_the_temporary_name_cannot_truncate_its_target() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let pod = gone(&home, &tmp.path().join("gone"));
    let target = tmp.path().join("unrelated");
    fs::write(&target, "keep").unwrap();
    let link = pod.join("pod.json.tmp");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, link).unwrap();
    #[cfg(windows)]
    fs::hard_link(&target, link).unwrap();
    assert_eq!(bp(&home, &["gc"], 0)["pods"][0]["outcome"], "clean");
    assert_eq!(fs::read_to_string(target).unwrap(), "keep");
}

#[test]
fn a_hard_link_to_a_live_pods_ledger_is_not_a_teardown_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let home = base.join("home");
    let a = gone(&home, &base.join("gone"));
    let b = gone(&home, &base.join("live"));
    fs::rename(base.join("live.old"), base.join("live")).unwrap();
    let ledger = b.join("ledger.jsonl");
    let original = fs::read(&ledger).unwrap();
    fs::remove_file(a.join("ledger.jsonl")).unwrap();
    fs::hard_link(&ledger, a.join("ledger.jsonl")).unwrap();
    let doc = bp(&home, &["gc"], 1);
    assert_eq!(doc["pods"].as_array().unwrap().len(), 1);
    assert_eq!(doc["pods"][0]["outcome"], "failed");
    assert_eq!(fs::read(ledger).unwrap(), original);
    assert!(a.join("pod.json").exists() && b.join("pod.json").exists());
}

#[test]
fn ignores_unrelated_files_but_reports_a_file_replacing_a_pod() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let pods = home.join("pods");
    fs::create_dir(&pods).unwrap();
    fs::write(pods.join(".DS_Store"), "unrelated").unwrap();
    assert_eq!(bp(home, &["gc"], 0)["pods"], json!([]));
    fs::write(pods.join("broken-12345678"), "broken").unwrap();
    assert_eq!(bp(home, &["gc"], 1)["pods"][0]["outcome"], "failed");
}

#[cfg(unix)]
#[test]
fn root_inspection_errors_are_reported_only_after_taking_the_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let home = base.join("home");
    let pod = gone(&home, &base.join("parent/root"));
    let lock = lock_pod(&home, &pod);
    fs::rename(base.join("parent"), base.join("saved")).unwrap();
    // ELOOP even as root, unlike a permission-based fixture.
    std::os::unix::fs::symlink("parent", base.join("parent")).unwrap();
    assert_eq!(bp(&home, &["gc"], 0)["pods"][0]["outcome"], "busy");
    drop(lock);
    assert_eq!(bp(&home, &["gc"], 1)["pods"][0]["outcome"], "failed");
    assert!(pod.join("pod.json").exists());
}

#[cfg(unix)]
#[path = "gc/labels.rs"]
mod labels;

#[test]
fn run_log_scopes_collected_errors_to_the_pod_or_the_whole_registry() {
    let broken = "broken-12345678";
    let owner = "owner-87654321";
    for registry_error in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join("pods")).unwrap();
        fs::write(home.join("pods").join(broken), "not a directory").unwrap();
        let registry = if registry_error {
            "broken".to_owned()
        } else {
            // Fail the pod-specific sweep, after a successful registry snapshot.
            fs::create_dir_all(home.join("locks").join(format!("{owner}.lock"))).unwrap();
            json!({"v":1,"ports":{"20000":{"pod":owner,"name":"web"}}}).to_string()
        };
        fs::write(home.join("ports.json"), registry).unwrap();
        let doc = bp(home, &["gc"], 1);
        let log = fs::read_dir(home.join("runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap();
        let errors: Vec<Value> = fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row.get("error").is_some())
            .collect();
        let scope = (!registry_error).then_some(owner);
        assert_eq!(
            errors,
            [
                json!({"pod":broken, "error":doc["pods"][0]["error"]["code"]}),
                json!({"pod":scope, "error":doc["port_gc"][0]["error"]["code"]}),
            ]
        );
    }
}
