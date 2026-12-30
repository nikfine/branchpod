//! Collect missing worktrees, orphaned services and stale port registrations.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod orphans;

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::plugins::Outbox;
use crate::pod::{META_VERSION, PodMeta, Store, pod_id};
use crate::ports::{Owner, Registry};
use crate::{down, worktree};

pub(crate) enum PortOutcome {
    Busy,
    Released(Vec<u16>),
}

pub(crate) fn port_snapshot(store: &Store) -> Result<BTreeMap<u16, Owner>> {
    if metadata(&store.home().join("ports.json"))?.is_none() {
        return Ok(BTreeMap::new());
    }
    Registry::new(store.home()).list()
}

fn absent(store: &Store, id: &str) -> Result<bool> {
    let parent = store.home().join("pods");
    check_pods(store)?;
    fs::read_dir(&parent).with_context(|| format!("cannot open {}", parent.display()))?;
    Ok(metadata(&store.pod_dir(id))?.is_none())
}

pub(crate) fn collect_ports(
    store: &Store,
    id: &str,
    snapshot: &BTreeMap<u16, Owner>,
) -> Result<Option<PortOutcome>> {
    if !absent(store, id)? {
        return Ok(None);
    }
    let Some(_lock) = store.try_lock_pod(id, "gc")? else {
        return Ok(Some(PortOutcome::Busy));
    };
    let ports = Registry::new(store.home()).release_pod(id, snapshot, || absent(store, id))?;
    Ok((!ports.is_empty()).then_some(PortOutcome::Released(ports)))
}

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
        let entry = entry?;
        if let Ok(id) = entry.file_name().into_string() {
            // Ignore ordinary litter (e.g. .DS_Store), not a file replacing a pod directory.
            if !id.rsplit_once('-').is_some_and(|(_, hash)| {
                hash.len() == 8 && hash.bytes().all(|c| c.is_ascii_hexdigit())
            }) && entry.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

pub(crate) fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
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

pub(crate) fn read_meta(store: &Store, id: &str) -> Result<Option<PodMeta>> {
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
pub(crate) enum ServiceError {
    Left(anyhow::Error),
    Failed(anyhow::Error),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) enum ServiceSweep {
    Busy,
    Left(anyhow::Error),
    Checked(Vec<(String, Result<(), ServiceError>)>),
}

pub(crate) enum Outcome {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Services(Result<ServiceSweep>),
    Busy(Option<PodMeta>),
    Done(PodMeta, down::Report),
}

pub(crate) fn collect(
    store: &Store,
    id: &str,
    outbox: &mut Outbox,
    starting: impl FnOnce(&PodMeta),
) -> Result<Option<Outcome>> {
    let meta = read_meta(store, id)?;
    if let Some(meta) = &meta {
        // Inspection errors may be transient during up/down. Only report them under lock.
        if let Ok(Some(_root)) = metadata(&meta.worktree) {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if _root.is_dir() && matches!(meta.unfinished, None | Some(crate::pod::Unfinished::Up))
            {
                return Ok(Some(Outcome::Services(orphans::collect(
                    store, meta, outbox,
                ))));
            }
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
    collect_candidate(store, id, meta, outbox, starting)
}

fn check_ledger(store: &Store, id: &str) -> Result<()> {
    let ledger = store.ledger_path(id);
    if let Some(file) = metadata(&ledger)? {
        ensure!(file.is_file(), "not a regular ledger");
        ensure!(
            crate::fsutil::single_link(&ledger, &file)?,
            "ledger has multiple links"
        );
    }
    Ok(())
}

fn collect_candidate(
    store: &Store,
    id: &str,
    first: Option<PodMeta>,
    outbox: &mut Outbox,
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
    check_parent(root)?;
    check_ledger(store, id)?;
    // An offline parent may have returned with the worktree during the checks above.
    if metadata(root)?.is_some() {
        return Ok(None);
    }
    starting(&meta);
    let report = outbox.observe(store, id, &meta.plugins, true, || {
        down::teardown_missing(store, &meta)
    })?;
    Ok(Some(Outcome::Done(meta, report)))
}

/// NotFound also covers a missing drive or ancestor. Require a reachable, unchanged parent.
pub(crate) fn check_parent(root: &Path) -> Result<()> {
    let parent = root.parent().context("missing filesystem root")?;
    ensure!(
        worktree::canonical(parent)? == dunce::simplified(parent),
        "parent changed: {}",
        parent.display()
    );
    fs::read_dir(parent).with_context(|| format!("cannot open {}", parent.display()))?;
    Ok(())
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
        assert!(
            collect_candidate(&store, "gone", None, &mut Outbox::default(), |_| panic!()).is_err()
        );
        assert!(other.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn a_long_root_can_have_a_short_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let base = worktree::canonical(tmp.path()).unwrap();
        let store = Store::at(base.join("home"));
        let parent = base.join("p".repeat(100));
        fs::create_dir(&parent).unwrap();
        let parent = worktree::canonical(&parent).unwrap();
        let long = fs::canonicalize(&parent).unwrap().join("w".repeat(170));
        fs::create_dir(&long).unwrap();
        let root = worktree::canonical(&long).unwrap();
        assert_ne!(root.parent().unwrap(), parent);
        assert_eq!(dunce::simplified(root.parent().unwrap()), parent);
        let mark: crate::mark::Mark = serde_json::from_value(serde_json::json!({
            "path": root.join(".branchpod"), "id": "test"
        }))
        .unwrap();
        assert!(mark.inside(&parent));
        fs::remove_dir(&root).unwrap();
        let id = pod_id(&root);
        store
            .write_meta(&PodMeta {
                v: META_VERSION,
                id: id.clone(),
                worktree: root,
                main_checkout: None,
                unfinished: None,
                mark: None,
                config_hash: None,
                plugins: BTreeMap::new(),
                caution: None,
            })
            .unwrap();
        assert!(
            matches!(collect(&store, &id, &mut Outbox::default(), |_| {}).unwrap(), Some(Outcome::Done(_, report)) if report.is_clean())
        );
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
            plugins: BTreeMap::new(),
            caution: None,
        };
        store.write_meta(&meta).unwrap();
        let first = read_meta(&store, &id).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(
            collect_candidate(
                &store,
                &id,
                first.clone(),
                &mut Outbox::default(),
                |_| panic!()
            )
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
            collect_candidate(&store, &id, first, &mut Outbox::default(), |_| panic!())
                .unwrap()
                .is_none()
        );
        assert_eq!(store.meta(&id).unwrap(), Some(meta.clone()));

        meta.worktree = base.join("wrong");
        store.write_meta(&meta).unwrap();
        assert!(collect(&store, &id, &mut Outbox::default(), |_| panic!()).is_err());
        assert_eq!(store.meta(&id).unwrap(), Some(meta));
    }
}
