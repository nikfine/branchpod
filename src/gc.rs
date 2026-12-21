//! Collect pods whose worktree root has gone away, not merely ceased to be a git worktree.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::pod::{META_VERSION, PodMeta, Store, pod_id};
use crate::{down, worktree};

/// Snapshot names only. A bad pod must not hide the rest, nor supply the name of the lock to take.
pub(crate) fn ids(store: &Store) -> Result<Vec<String>> {
    let dir = store.home().join("pods");
    check_pods(store)?;
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    let mut ids = Vec::new();
    for entry in entries {
        if let Ok(id) = entry?.file_name().into_string() {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

// A redirected pods directory would let us tear down a different home under our locks.
fn check_pods(store: &Store) -> Result<()> {
    let dir = store.home().join("pods");
    if let Some(entry) = metadata(&dir)? {
        ensure!(entry.is_dir(), "not a directory: {}", dir.display());
    }
    Ok(())
}

fn read_meta(store: &Store, id: &str) -> Result<Option<PodMeta>> {
    check_pods(store)?;
    let dir = store.pod_dir(id);
    let Some(entry) = metadata(&dir)? else {
        return Ok(None);
    };
    ensure!(entry.is_dir(), "not a pod directory: {}", dir.display());
    let Some(file) = metadata(&dir.join("pod.json"))? else {
        return Ok(None);
    };
    ensure!(file.is_file(), "not a regular pod.json");
    let Some(meta) = store.meta(id)? else {
        return Ok(None);
    };
    let root = &meta.worktree;
    ensure!(
        meta.v == META_VERSION && root.is_absolute() && meta.id == id && pod_id(root) == id,
        "invalid pod identity or version in {}",
        dir.display()
    );
    Ok(Some(meta))
}

pub(crate) enum Outcome {
    Busy(Option<PodMeta>),
    Done(PodMeta, down::Report),
}

pub(crate) fn collect(
    store: &Store,
    id: &str,
    starting: impl FnOnce(&PodMeta),
) -> Result<Option<Outcome>> {
    let meta = read_meta(store, id)?;
    if let Some(meta) = &meta {
        if metadata(&meta.worktree)?.is_some() {
            return Ok(None);
        }
    } else if metadata(&store.ledger_path(id))?.is_none() {
        return Ok(None);
    } else {
        // Without metadata we have not checked the name against pod_id yet.
        ensure!(
            id.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "invalid pod directory name"
        );
    }
    collect_candidate(store, id, meta, starting)
}

fn collect_candidate(
    store: &Store,
    id: &str,
    first: Option<PodMeta>,
    starting: impl FnOnce(&PodMeta),
) -> Result<Option<Outcome>> {
    let Some(_lock) = store.try_lock_pod(id, "gc")? else {
        return Ok(Some(Outcome::Busy(first)));
    };
    // An entire down/up pair could have fit between the first look and the lock.
    let Some(meta) = read_meta(store, id)? else {
        ensure!(
            metadata(&store.ledger_path(id))?.is_none(),
            "ledger without pod.json"
        );
        return Ok(None);
    };
    let root = &meta.worktree;
    if first.as_ref() != Some(&meta) || metadata(root)?.is_some() {
        return Ok(None);
    }
    // NotFound also covers a missing drive or ancestor. Require a reachable, unchanged parent.
    let parent = root.parent().context("missing filesystem root")?;
    ensure!(
        worktree::canonical(parent)? == parent,
        "parent changed: {}",
        parent.display()
    );
    fs::read_dir(parent).with_context(|| format!("cannot open {}", parent.display()))?;
    if let Some(file) = metadata(&store.ledger_path(id))? {
        ensure!(file.is_file(), "not a regular ledger");
    }
    starting(&meta);
    let report = down::teardown_missing(store, &meta)?;
    Ok(Some(Outcome::Done(meta, report)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_redirected_pods_at_scan_and_after_locking() {
        let tmp = tempfile::tempdir().unwrap();
        let base = worktree::canonical(tmp.path()).unwrap();
        let store = Store::at(base.join("a"));
        fs::create_dir(store.home()).unwrap();
        let other = base.join("b/pods");
        fs::create_dir_all(&other).unwrap();
        let link = store.home().join("pods");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, link).unwrap();
        #[cfg(windows)]
        junction::create(&other, link).unwrap();
        assert!(ids(&store).is_err());
        assert!(collect_candidate(&store, "gone", None, |_| panic!()).is_err());
        assert!(other.is_dir());
    }

    #[test]
    fn rechecks_both_the_root_and_the_pod_under_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let base = worktree::canonical(tmp.path()).unwrap();
        let store = Store::at(base.join("home"));
        let root = base.join("gone");
        let id = pod_id(&root);
        let mut meta = PodMeta {
            v: META_VERSION,
            id: id.clone(),
            worktree: root.clone(),
            main_checkout: None,
            unfinished: None,
            mark: None,
            config_hash: None,
        };
        store.write_meta(&meta).unwrap();
        let first = read_meta(&store, &id).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(
            collect_candidate(&store, &id, first.clone(), |_| panic!())
                .unwrap()
                .is_none()
        );
        fs::remove_dir(&root).unwrap();
        meta.mark = Some(
            serde_json::from_value(
                serde_json::json!({"path": root.join(".git/.branchpod"), "id": "new"}),
            )
            .unwrap(),
        );
        store.write_meta(&meta).unwrap();
        assert!(
            collect_candidate(&store, &id, first, |_| panic!())
                .unwrap()
                .is_none()
        );
        assert_eq!(store.meta(&id).unwrap(), Some(meta.clone()));

        meta.worktree = base.join("wrong");
        store.write_meta(&meta).unwrap();
        assert!(collect(&store, &id, |_| panic!()).is_err());
        assert_eq!(store.meta(&id).unwrap(), Some(meta));
    }
}
