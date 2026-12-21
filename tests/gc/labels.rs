//! A synthetic provider reads a private result file and records calls in the synthetic home.
use super::{Command, Path, bp, fs};

fn setup(home: &Path, root: &Path, failed: bool) -> String {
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
create = ["sh", "-c", "echo known"]
gc = ["sh", "-c", 'echo "$1" >> queries; cat results', "query", "{{pod.id}}"]
destroy = ["sh", "-c", 'echo "$1" >> calls; test ! -f "fail-$1"', "remove", "{{command.app.stdout}}"]
"#;
    let config = if failed {
        config.replace("echo known", "echo error; exit 1")
    } else {
        config.to_owned()
    };
    fs::write(root.join("branchpod.toml"), config).unwrap();
    bp(home, &["up", root.to_str().unwrap()], i32::from(failed));
    let pod = fs::read_dir(home.join("pods"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    pod.file_name().unwrap().to_str().unwrap().to_owned()
}

#[test]
fn saved_query_merges_known_and_extra_ids_only_for_missing_pods() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    let pod = setup(home, &root, false);
    fs::write(
        home.join("results"),
        format!("{pod}\tapp\tknown\r\n{pod}\tapp\textra\n"),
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
        format!("{pod}\n")
    );
}

#[test]
fn invalid_tail_blocks_the_whole_batch_even_the_known_id() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("work");
    let pod = setup(home, &root, false);
    fs::rename(root, home.join("old")).unwrap();
    for tail in [
        "private-garbage".to_owned(),
        format!("{pod}\tother\tknown"),
        "other\tapp\tknown".into(),
    ] {
        fs::write(home.join("results"), format!("{pod}\tapp\textra\n{tail}\n")).unwrap();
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
    let pod = setup(home, &root, true);
    fs::write(home.join("results"), format!("{pod}\tapp\trecovered\n")).unwrap();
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
    let pod = setup(home, &root, false);
    fs::rename(&root, home.join("old")).unwrap();
    fs::write(
        home.join("results"),
        format!("{pod}\tapp\tsecond\n{pod}\tapp\tthird\n"),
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
    fs::write(home.join("results"), format!("{pod}\tapp\tnew\n")).unwrap();
    bp(home, &["gc"], 0);
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "known\nsecond\nnew\nsecond\nthird\n"
    );
}
