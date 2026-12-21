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
