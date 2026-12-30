//! Pods: the per-worktree unit `bp` manages, and where their state lives.
//!
//! State is kept in the user data directory, not inside the worktree, so it survives the worktree
//! being deleted behind our back, the case `gc` exists for.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ledger;
use crate::mark::Mark;

pub(crate) const META_VERSION: u32 = 1;
pub(crate) const HOME_ENV: &str = "BRANCHPOD_HOME";

/// Stable identifier: a readable slug of the directory name plus a hash of the full path.
/// Used in labels (`bp.pod=<id>`), so it is limited to `[a-z0-9-]`.
pub(crate) fn pod_id(worktree_root: &Path) -> String {
    let slug: String = worktree_root
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug: String = slug
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug
        .chars()
        .take(24)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned();

    let digest = Sha256::digest(path_key(worktree_root).as_bytes());
    let hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();

    if slug.is_empty() {
        format!("pod-{hash}")
    } else {
        format!("{slug}-{hash}")
    }
}

// A registry owner supplies both a path component and a lock name. Accept only the
// shape produced by pod_id, even if a different spelling would work on this host.
pub(crate) fn valid_id(id: &str) -> bool {
    id.rsplit_once('-').is_some_and(|(slug, hash)| {
        slug.len() <= 24
            && slug.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            })
            && hash.len() == 8
            && hash
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}

/// Path form used for identity. Windows and macOS file systems are case-insensitive by default,
/// so case differences in how a caller spells the path must not create a second pod.
fn path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.trim_end_matches('/');
    if cfg!(any(windows, target_os = "macos")) {
        s.to_lowercase()
    } else {
        s.to_owned()
    }
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PodMeta {
    pub(crate) v: u32,
    pub(crate) id: String,
    pub(crate) worktree: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) main_checkout: Option<PathBuf>,
    /// Set while `bp up` or `bp down` changes the pod; still set afterwards if it failed or was
    /// interrupted. The ledger does not tell: what `up` rejects while planning is not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unfinished: Option<Unfinished>,
    /// What tells the worktree from another one at the same path. Versions before it did not mark
    /// worktrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mark: Option<Mark>,
    /// Of the config it was created from ([`crate::config::Config::hash`]). Recorded since `mark` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config_hash: Option<String>,
    /// The plugins that the last `bp up` was told to use, with their time limits in seconds: `bp down`
    /// and `bp gc` do not read the config.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) plugins: BTreeMap<String, u64>,
    /// What the user has to think of before `bp down`: `up` passed over the mark of another pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) caution: Option<String>,
}

/// What a pod is in the middle of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Unfinished {
    Up,
    Down,
    /// Written by a newer version. Without it such a pod, and with it every list of pods, could not
    /// be read.
    #[serde(other)]
    Other,
}

impl PodMeta {
    pub(crate) fn with(&self, unfinished: Option<Unfinished>) -> PodMeta {
        PodMeta {
            unfinished,
            ..self.clone()
        }
    }
}

/// The `bp` home: `$BRANCHPOD_HOME`, or the platform's local data directory. [`Store::open`] makes
/// it absolute, so every path derived from it means the same in any working directory.
pub(crate) struct Store {
    home: PathBuf,
}

/// The home for this value of the variable (an empty one means "not set"), as an absolute path:
/// the supervisor and the commands run in other directories. The default is not always absolute
/// either (a relative `$HOME`). Not canonicalized: the home need not exist yet, and links in it
/// stay as the user spelled them.
fn resolve_home(
    var: Option<OsString>,
    default: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    let home = match var {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => default()?,
    };
    std::path::absolute(&home)
        .with_context(|| format!("cannot resolve the branchpod home {}", home.display()))
}

impl Store {
    pub(crate) fn open() -> Result<Store> {
        let home = resolve_home(std::env::var_os(HOME_ENV), || {
            let dirs = directories::ProjectDirs::from("", "", "branchpod")
                .context("cannot determine the user data directory")?;
            Ok(dirs.data_local_dir().to_path_buf())
        })?;
        Ok(Store { home })
    }

    /// Another home, only to look at.
    pub(crate) fn of(home: &Path) -> Store {
        Store {
            home: home.to_path_buf(),
        }
    }

    #[cfg(test)]
    pub(crate) fn at(home: PathBuf) -> Store {
        Store { home }
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn pod_dir(&self, id: &str) -> PathBuf {
        self.home.join("pods").join(id)
    }

    pub(crate) fn ledger_path(&self, id: &str) -> PathBuf {
        self.pod_dir(id).join("ledger.jsonl")
    }

    pub(crate) fn write_meta(&self, meta: &PodMeta) -> Result<()> {
        let dir = self.pod_dir(&meta.id);
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join("pod.json");
        crate::fsutil::write_atomic(&path, &serde_json::to_vec_pretty(meta)?)
            .with_context(|| format!("cannot write {}", path.display()))
    }

    /// `None` when there is no pod `id` (any more).
    pub(crate) fn meta(&self, id: &str) -> Result<Option<PodMeta>> {
        let path = self.pod_dir(id).join("pod.json");
        let bytes = match crate::fsutil::retry(|| fs::read(&path)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("cannot parse {}", path.display()))
    }

    pub(crate) fn list(&self) -> Result<Vec<PodMeta>> {
        self.read_pods(false)
    }

    pub(crate) fn read_pods(&self, strict: bool) -> Result<Vec<PodMeta>> {
        let dir = self.home.join("pods");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
        };
        let mut pods = Vec::new();
        for entry in entries {
            let path = entry?.path().join("pod.json");
            // Being replaced, it may not open for a moment on Windows.
            let bytes = match crate::fsutil::retry(|| fs::read(&path)) {
                Ok(bytes) => bytes,
                Err(e) if !strict || e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
            };
            let meta: PodMeta = serde_json::from_slice(&bytes)
                .with_context(|| format!("cannot parse {}", path.display()))?;
            pods.push(meta);
        }
        pods.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(pods)
    }

    /// Finds a known pod by its worktree path. Works when the directory no longer exists, which
    /// is why it compares recorded paths instead of recomputing an id from a canonical path.
    pub(crate) fn find_by_worktree(&self, path: &Path) -> Result<Option<PodMeta>> {
        Ok(self
            .list()?
            .into_iter()
            .find(|p| same_path(&p.worktree, path)))
    }

    pub(crate) fn resources(&self, id: &str) -> Result<Vec<ledger::ResourceState>> {
        Ok(ledger::state(&ledger::read(&self.ledger_path(id))?))
    }

    /// Removes the state of pod `id` once nothing recorded in it is left; its ledger is moved to the
    /// history. Everything else goes before `pod.json`: interrupted or failing before that, the pod
    /// is still listed with nothing to tear down, and the next `bp down` finishes the removal. The
    /// ledger goes right before it. The lock file is kept (see `podlock`). The caller holds the pod
    /// lock.
    pub(crate) fn remove_pod(&self, id: &str) -> Result<()> {
        use crate::fsutil::retry;

        let checked = |path: &Path, result: std::io::Result<()>| match result {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("cannot remove {}", path.display()))
            }
            _ => Ok(()),
        };
        let dir = self.pod_dir(id);
        let meta = dir.join("pod.json");
        let ledger = self.ledger_path(id);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path == meta || path == ledger {
                continue;
            }
            let result = if entry.file_type()?.is_dir() {
                retry(|| fs::remove_dir_all(&path))
            } else {
                retry(|| fs::remove_file(&path))
            };
            checked(&path, result)?;
        }
        match fs::symlink_metadata(&ledger) {
            Ok(found) if found.len() > 0 => self.keep_ledger(id, ledger::now_ms())?,
            Ok(_) => checked(&ledger, retry(|| fs::remove_file(&ledger)))?,
            Err(e) => checked(&ledger, Err(e))?,
        }
        checked(&meta, retry(|| fs::remove_file(&meta)))?;
        checked(&dir, retry(|| fs::remove_dir(&dir)))
    }

    /// Moves the ledger of pod `id` to `history/<pod id>-<time>.jsonl`, or a numbered name if there
    /// is such a file. Nobody else takes the name meanwhile: the caller holds the pod lock.
    fn keep_ledger(&self, id: &str, now_ms: u64) -> Result<()> {
        use crate::fsutil;

        let ledger = self.ledger_path(id);
        let history = self.home.join("history");
        let moved = || -> std::io::Result<()> {
            fsutil::create_private_dir(&history)?;
            fsutil::sync_parent(&history)?;
            let mut target = history.join(format!("{id}-{now_ms}.jsonl"));
            let mut n = 0;
            while target.try_exists()? {
                n += 1;
                target = history.join(format!("{id}-{now_ms}-{n}.jsonl"));
            }
            fsutil::retry(|| fs::rename(&ledger, &target))?;
            // On disk before `pod.json` goes.
            fsutil::sync_parent(&target)
        };
        moved()
            .with_context(|| format!("cannot move {} to {}", ledger.display(), history.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_is_stable_readable_and_label_safe() {
        let a = pod_id(Path::new("/work/My Feature_branch"));
        assert_eq!(a, pod_id(Path::new("/work/My Feature_branch/")));
        assert!(a.starts_with("my-feature-branch-"), "{a}");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
        assert_ne!(a, pod_id(Path::new("/other/My Feature_branch")));
        assert!(pod_id(Path::new("/work/\u{e9}")).starts_with("pod-"));
    }

    #[test]
    fn home_is_the_variable_or_the_default_and_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let default = || Ok(PathBuf::from("default"));
        let home = |var: Option<&str>| resolve_home(var.map(OsString::from), default).unwrap();
        assert_eq!(home(Some("rel-\u{fc}")), cwd.join("rel-\u{fc}"));
        // Also when the default is relative.
        assert_eq!(home(None), cwd.join("default"));
        assert_eq!(home(Some("")), cwd.join("default"));
        let absolute = cwd.join("no such directory");
        assert_eq!(home(absolute.to_str()), absolute);
        // The default is not needed, so it may fail.
        assert!(resolve_home(Some("x".into()), || anyhow::bail!("no default")).is_ok());
        assert!(resolve_home(None, || anyhow::bail!("no default")).is_err());
    }

    #[test]
    fn finds_pod_by_recorded_path_even_if_gone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        let worktree = dir.path().join("gone-worktree");
        let meta = PodMeta {
            v: META_VERSION,
            id: pod_id(&worktree),
            worktree: worktree.clone(),
            main_checkout: None,
            unfinished: None,
            mark: None,
            config_hash: None,
            plugins: BTreeMap::new(),
            caution: None,
        };
        store.write_meta(&meta).unwrap();

        assert_eq!(store.find_by_worktree(&worktree).unwrap(), Some(meta));
        assert_eq!(
            store.find_by_worktree(&dir.path().join("other")).unwrap(),
            None
        );
    }

    fn history(store: &Store) -> Vec<PathBuf> {
        let entries = fs::read_dir(store.home().join("history"));
        let entries = entries.into_iter().flatten();
        entries.map(|e| e.unwrap().path()).collect()
    }

    /// A pod with a ledger that says `text`.
    fn pod(store: &Store, text: &str) -> PathBuf {
        let meta = r#"{ "v": 1, "id": "p", "worktree": "/wt" }"#;
        store
            .write_meta(&serde_json::from_str(meta).unwrap())
            .unwrap();
        fs::write(store.ledger_path("p"), text).unwrap();
        store.pod_dir("p")
    }

    #[test]
    fn the_ledger_is_all_that_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("caf\u{e9}"));
        for n in 1..=2 {
            let dir = pod(&store, "x\n");
            fs::create_dir(dir.join("logs")).unwrap();
            fs::write(dir.join("logs").join("a.log"), "log").unwrap();
            drop(ledger::Ledger::open(&store.ledger_path("p")).unwrap());
            store.remove_pod("p").unwrap();
            assert!(!dir.exists());
            assert!(store.list().unwrap().is_empty());
            let kept = history(&store);
            assert_eq!(kept.len(), n);
            for path in kept {
                assert_eq!(fs::read_to_string(&path).unwrap(), "x\n");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode(&path), 0o600);
                    assert_eq!(mode(path.parent().unwrap()), 0o700);
                }
            }
        }
        // Nothing to keep.
        for without in [false, true] {
            let dir = pod(&store, "");
            if without {
                fs::remove_file(store.ledger_path("p")).unwrap();
            }
            store.remove_pod("p").unwrap();
            assert!(!dir.exists());
            assert_eq!(history(&store).len(), 2);
        }
    }

    #[test]
    fn a_kept_ledger_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().to_path_buf());
        for text in ["1", "2", "3"] {
            pod(&store, text);
            store.keep_ledger("p", 7).unwrap();
        }
        assert_eq!(history(&store).len(), 3);
        for (name, text) in [("p-7", "1"), ("p-7-1", "2"), ("p-7-2", "3")] {
            let path = tmp.path().join("history").join(format!("{name}.jsonl"));
            assert_eq!(fs::read_to_string(path).unwrap(), text);
        }
    }

    #[test]
    fn an_interrupted_removal_is_finished_with_one_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().to_path_buf());
        // Before the ledger was moved, and after.
        for moved in [false, true] {
            let dir = pod(&store, "x");
            if moved {
                store.keep_ledger("p", 7).unwrap();
            }
            assert_eq!(store.list().unwrap().len(), 1);
            store.remove_pod("p").unwrap();
            assert!(!dir.exists());
            let kept = history(&store);
            assert_eq!(kept.len(), 1, "{kept:?}");
            fs::remove_file(&kept[0]).unwrap();
        }
    }

    #[test]
    fn a_ledger_that_cannot_be_moved_stays_with_its_pod() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().to_path_buf());
        let dir = pod(&store, "x");
        let log = dir.join("logs").join("a.log");
        fs::create_dir(dir.join("logs")).unwrap();
        fs::write(&log, "log").unwrap();
        let in_the_way = tmp.path().join("history");
        fs::write(&in_the_way, "").unwrap();
        let err = store.remove_pod("p").unwrap_err();
        assert!(format!("{err:#}").contains("cannot move"), "{err:#}");
        // The ledger goes after everything else but `pod.json`.
        assert!(!log.exists());
        assert_eq!(fs::read_to_string(store.ledger_path("p")).unwrap(), "x");
        assert_eq!(store.list().unwrap().len(), 1);
        fs::remove_file(&in_the_way).unwrap();
        store.remove_pod("p").unwrap();
        assert!(!dir.exists());
        assert_eq!(history(&store).len(), 1);
    }

    /// Written by older versions, and read by them: no field is required or refused.
    #[test]
    fn only_a_pod_that_is_unfinished_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        assert_eq!(store.meta("p").unwrap(), None);
        let meta: PodMeta =
            serde_json::from_str(r#"{ "v": 1, "id": "p", "worktree": "/wt", "later": 1 }"#)
                .unwrap();
        assert_eq!(meta.unfinished, None);
        let newer = r#"{ "v": 1, "id": "p", "worktree": "/wt", "unfinished": "gc" }"#;
        let newer: PodMeta = serde_json::from_str(newer).unwrap();
        assert_eq!(newer.unfinished, Some(Unfinished::Other));
        store
            .write_meta(&meta.with(Some(Unfinished::Down)))
            .unwrap();
        let text = fs::read_to_string(store.pod_dir("p").join("pod.json")).unwrap();
        assert!(text.contains(r#""unfinished": "down""#), "{text}");
        let read = store.meta("p").unwrap().unwrap();
        assert_eq!(read.unfinished, Some(Unfinished::Down));
        store.write_meta(&read.with(None)).unwrap();
        let text = fs::read_to_string(store.pod_dir("p").join("pod.json")).unwrap();
        assert!(!text.contains("unfinished"), "{text}");
        assert_eq!(store.meta("p").unwrap(), Some(meta));
    }
}
