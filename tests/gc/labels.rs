//! A synthetic provider reads a private result file and records calls in the synthetic home.
use super::{Command, Path, bp, fs};

fn configure(root: &Path, create: &str) {
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    let config = r#"version = 1
[[command]]
name = "app"
create = CREATE
gc = ["sh", "-c", 'echo "$1 $2" >> queries; cat results', "query", "{{pod.id}}", "{{gc.attempt}}"]
destroy = ["sh", "-c", 'echo "$1" >> calls; test ! -f "fail-$1"', "remove", "{{ command.app.stdout }}"]
"#;
    fs::write(
        root.join("branchpod.toml"),
        config.replace("CREATE", create),
    )
    .unwrap();
}

fn setup(home: &Path, root: &Path, failed: bool) -> (String, String) {
    let script = if failed {
        "echo error; exit 1"
    } else {
        "echo known"
    };
    configure(
        root,
        &serde_json::json!([
            "sh",
            "-c",
            format!("echo \"$1\" > attempt; {script}"),
            "create",
            "{{gc.attempt}}"
        ])
        .to_string(),
    );
    bp(home, &["up", root.to_str().unwrap()], i32::from(failed));
    identity(home, root)
}

fn identity(home: &Path, root: &Path) -> (String, String) {
    let pod = fs::read_dir(home.join("pods"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let attempt = fs::read_to_string(root.join("attempt"))
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(attempt.len(), 32);
    (
        pod.file_name().unwrap().to_str().unwrap().to_owned(),
        attempt,
    )
}

#[test]
fn saved_query_merges_known_and_extra_ids_only_for_missing_pods() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    let (pod, attempt) = setup(home, &root, false);
    fs::write(
        home.join("results"),
        format!("{pod}\tapp\t{attempt}\tknown\r\n{pod}\tapp\t{attempt}\textra\n"),
    )
    .unwrap();
    fs::write(root.join("branchpod.toml"), "not the original config").unwrap();
    assert_eq!(bp(home, &["gc"], 0)["pods"], serde_json::json!([]));
    assert!(!home.join("queries").exists());
    fs::rename(&root, home.join("old")).unwrap();
    fs::write(home.join("branchpod.toml"), "not a config either").unwrap();
    let doc = bp(home, &["gc"], 0);
    assert_eq!(doc["pods"][0]["resources"][0]["outcome"], "destroyed");
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "extra\nknown\n"
    );
    assert_eq!(
        fs::read_to_string(home.join("queries")).unwrap(),
        format!("{pod} {attempt}\n")
    );
}

#[test]
fn invalid_tail_blocks_the_whole_batch_even_the_known_id() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    let (pod, attempt) = setup(home, &root, false);
    fs::rename(root, home.join("old")).unwrap();
    for tail in [
        "private-garbage".to_owned(),
        format!("{pod}\tother\t{attempt}\tknown"),
        format!("other\tapp\t{attempt}\tknown"),
        format!("{pod}\tapp\t{}\tknown", "b".repeat(32)),
    ] {
        fs::write(
            home.join("results"),
            format!("{pod}\tapp\t{attempt}\textra\n{tail}\n"),
        )
        .unwrap();
        let doc = bp(home, &["gc"], 3);
        assert_eq!(doc["pods"][0]["resources"][0]["outcome"], "left");
        assert!(!doc.to_string().contains(&tail));
        assert!(!home.join("calls").exists());
    }
    fs::write(home.join("results"), "").unwrap();
    bp(home, &["gc"], 0);
    assert_eq!(fs::read_to_string(home.join("calls")).unwrap(), "known\n");
}

#[test]
fn failed_create_cannot_supply_an_id_and_down_preserves_the_query() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    let (pod, attempt) = setup(home, &root, true);
    fs::write(
        home.join("results"),
        format!("{pod}\tapp\t{attempt}\trecovered\n"),
    )
    .unwrap();
    let doc = bp(home, &["down", root.to_str().unwrap()], 3);
    assert!(doc["hint"].as_str().unwrap().contains("branchpod gc"));
    assert!(!home.join("queries").exists());
    assert!(!root.join("queries").exists());
    assert!(!root.join("calls").exists());
    fs::rename(root, home.join("old")).unwrap();
    bp(home, &["gc"], 0);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "recovered\n"
    );
}

#[test]
fn retry_keeps_unfinished_ids_but_does_not_restore_the_successful_create_id() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    let (pod, attempt) = setup(home, &root, false);
    fs::rename(&root, home.join("old")).unwrap();
    fs::write(
        home.join("results"),
        format!("{pod}\tapp\t{attempt}\tsecond\n{pod}\tapp\t{attempt}\tthird\n"),
    )
    .unwrap();
    fs::write(home.join("fail-second"), "").unwrap();
    bp(home, &["gc"], 3);
    bp(home, &["down", root.to_str().unwrap()], 3);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "known\nsecond\n"
    );
    fs::remove_file(home.join("fail-second")).unwrap();
    fs::write(
        home.join("results"),
        format!("{pod}\tapp\t{attempt}\tnew\n"),
    )
    .unwrap();
    bp(home, &["gc"], 0);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "known\nsecond\nnew\nsecond\nthird\n"
    );
}

#[test]
fn unstarted_creation_needs_no_query() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    configure(&root, r#"["./does-not-exist", "{{gc.attempt}}"]"#);
    bp(home, &["up", root.to_str().unwrap()], 1);
    fs::rename(root, home.join("old")).unwrap();
    let doc = bp(home, &["gc"], 0);
    assert_eq!(doc["pods"][0]["resources"][0]["outcome"], "nothing_to_undo");
    assert!(!home.join("queries").exists());
    assert!(!home.join("calls").exists());
}

#[test]
fn interrupted_up_waits_for_the_provider_even_after_an_early_match() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    // The test provider stays alive (bounded even on test failure) after the synthetic up dies.
    let script = r#"echo "$1" > attempt; touch started; n=0; while [ ! -f release ]; do n=$((n+1)); [ "$n" -lt 300 ] || exit 1; sleep 0.05; done; touch late"#;
    configure(
        &root,
        &serde_json::json!(["sh", "-c", script, "create", "{{gc.attempt}}"]).to_string(),
    );
    let mut up = Command::new(env!("CARGO_BIN_EXE_branchpod"))
        .env("BRANCHPOD_HOME", home)
        .arg("up")
        .arg(&root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let wait = |file: &Path| {
        let start = Instant::now();
        while !file.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{}",
                file.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&root.join("started"));
    let (pod, attempt) = identity(home, &root);
    up.kill().unwrap();
    up.wait().unwrap();
    let old = home.join("old");
    fs::rename(root, &old).unwrap();
    let labels = format!("{pod}\tapp\t{attempt}");
    for results in [
        String::new(),
        format!("{labels}\tearly\n"),
        format!("{labels}\t!complete\n"),
    ] {
        fs::write(home.join("results"), results).unwrap();
        let doc = bp(home, &["gc"], 3);
        assert_eq!(doc["pods"][0]["resources"][0]["outcome"], "left");
        assert!(!home.join("calls").exists());
    }
    fs::write(old.join("release"), "").unwrap();
    wait(&old.join("late"));
    fs::write(
        home.join("results"),
        format!("{labels}\tearly\n{labels}\tlate\n{labels}\t\t!complete\n"),
    )
    .unwrap();
    bp(home, &["gc"], 0);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "early\nlate\n"
    );
    assert_eq!(
        fs::read_to_string(home.join("queries")).unwrap(),
        format!("{pod} {attempt}\n").repeat(4)
    );
}

#[test]
fn a_signal_needs_confirmation_but_exit_zero_with_bad_output_does_not() {
    for (script, code) in [("kill -TERM $$", 3), ("echo --bad-id", 0)] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let root = home.join("work");
        configure(
            &root,
            &serde_json::json!(["sh", "-c", script, "create", "{{gc.attempt}}"]).to_string(),
        );
        bp(home, &["up", root.to_str().unwrap()], 1);
        fs::rename(root, home.join("old")).unwrap();
        fs::write(home.join("results"), "").unwrap();
        bp(home, &["gc"], code);
        assert!(home.join("queries").exists());
        assert!(!home.join("calls").exists());
    }
}
