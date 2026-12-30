//! The mark of a pod: a file in the git directory of its worktree that goes with the worktree, so
//! that a new one at the same path is not taken for it.
//!
//! It is recorded in `pod.json`, with its path, before it is written, so whatever is left of it is found
//! also when the worktree is gone or another one.
//!
//! A second file next to it names the `bp` home of the pod ([`Origin`]): the pods of a worktree have the
//! same id in every home, so they would use, and tear down, each other's containers. Nothing else is
//! written there.

use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::pod::{self, PodMeta, Store};
use crate::worktree::{self, Worktree};
use crate::{control, fsutil};

/// Git looks for refs in this directory, too: a name with a leading dot cannot be one.
const NAME: &str = ".branchpod";

/// A file of its own: versions up to 0.4.0 compare the whole mark with the id.
const ORIGIN_NAME: &str = ".branchpod-home";

/// For another `bp up` to judge and write a mark.
const LOCK_WAIT: Duration = Duration::from_secs(10);

const NO_ORIGIN: &str = "the worktree had the mark of another pod, which does not say in which \
                         branchpod home that is. If you use another BRANCHPOD_HOME as well, look for \
                         the pod there first: a teardown in this home may remove its containers";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    path: PathBuf,
    id: String,
}

impl Mark {
    /// A new mark of pod `pod` for the worktree with this git directory. Nothing is written yet.
    pub(crate) fn new(pod: &str, git_dir: &Path) -> Mark {
        Mark {
            path: git_dir.join(NAME),
            id: control::nonce(pod),
        }
    }

    /// Replaces any other mark: [`check`] comes first. The mark is that of pod `pod` in `store`.
    pub(crate) fn write(&self, pod: &str, store: &Store) -> Result<()> {
        // Before the mark, which could not be judged without it. Next to another one it says nothing.
        if let Some(origin) = Origin::new(self, pod, store) {
            origin.write(&self.origin_path())?;
        }
        write(&self.path, format!("{}\n", self.id).as_bytes())
    }

    /// Records the home of a pod that is up already: a version up to 0.4.0 did not, and a home may have
    /// been moved since. It is there for other homes only, so this is no reason to fail.
    pub(crate) fn renew_origin(&self, pod: &str, store: &Store) {
        let Some(origin) = Origin::new(self, pod, store) else {
            return;
        };
        let path = self.origin_path();
        let renew = || -> Result<()> {
            if Origin::read(&path)?.as_ref() == Some(&origin) {
                return Ok(());
            }
            let _lock = lock(path.parent().context("no git directory")?)?;
            if self.is_in(&self.path)? {
                origin.write(&path)?;
            }
            Ok(())
        };
        if let Err(e) = renew() {
            tracing::debug!(error = format!("{e:#}"), "home not recorded with the mark");
        }
    }

    /// Whether `wt` has this mark.
    pub(crate) fn is_on(&self, wt: &Worktree) -> Result<bool> {
        self.is_in(&wt.git_dir()?.join(NAME))
    }

    /// Whether `root`, where the marked worktree was, is the root of another one now. `false` if that
    /// is not certain, as for what a `git worktree remove` that failed halfway left.
    pub(crate) fn is_replaced_at(&self, root: &Path) -> bool {
        let wt = Worktree {
            root: root.to_path_buf(),
            main_checkout: None,
        };
        wt.is_there() && self.is_on(&wt).is_ok_and(|on| !on)
    }

    /// A mark inside a missing worktree went with it. Never follow its path back into a new one.
    pub(crate) fn inside(&self, root: &Path) -> bool {
        // The mark can cross the Windows length threshold even when the root does not.
        self.path
            .ancestors()
            .any(|p| dunce::simplified(p) == dunce::simplified(root))
    }

    /// Removes the mark; nothing to do if it is gone, or another one is in its place.
    pub(crate) fn remove(&self) -> Result<()> {
        // Of a write that was interrupted, maybe halfway.
        let tmp = self.path.with_file_name(format!("{NAME}.tmp"));
        if fs::read(&tmp).is_ok_and(|text| self.id.as_bytes().starts_with(text.trim_ascii())) {
            let _ = fsutil::remove_file_if_exists(&tmp);
        }
        let tmp = self.path.with_file_name(format!("{ORIGIN_NAME}.tmp"));
        let start = Origin::start(&self.id);
        if fs::read(&tmp).is_ok_and(|text| start.starts_with(&text) || text.starts_with(&start)) {
            let _ = fsutil::remove_file_if_exists(&tmp);
        }
        if self.is_in(&self.path)? {
            remove(&self.path)?;
        }
        // Last: as long as the mark is there, it can be told whose it is.
        let origin = self.origin_path();
        if Origin::read(&origin)?.is_some_and(|origin| origin.mark == self.id) {
            remove(&origin)?;
        }
        Ok(())
    }

    fn origin_path(&self) -> PathBuf {
        self.path.with_file_name(ORIGIN_NAME)
    }

    fn is_in(&self, path: &Path) -> Result<bool> {
        Ok(read(path)?.is_some_and(|text| self.is(&text)))
    }

    fn is(&self, text: &[u8]) -> bool {
        text.trim_ascii() == self.id.as_bytes()
    }
}

/// `None` if there is no such file.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match fsutil::retry(|| fs::read(path)) {
        Ok(text) => Ok(Some(text)),
        Err(e) => match e.kind() {
            // On Unix, a file in place of one of its directories is an error of its own.
            io::ErrorKind::NotFound
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::IsADirectory => Ok(None),
            _ => Err(e).with_context(|| format!("cannot read {}", path.display())),
        },
    }
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    fsutil::write_atomic(path, bytes).with_context(|| format!("cannot write {}", path.display()))
}

fn remove(path: &Path) -> Result<()> {
    fsutil::remove_file_if_exists(path).with_context(|| format!("cannot remove {}", path.display()))
}

/// Where the pod of a mark is recorded. Versions up to 0.4.0 neither write nor remove it, so it counts
/// only next to the mark that it names.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Origin {
    /// Has to stay the first field, see [`Origin::start`].
    mark: String,
    pod: String,
    /// Without links, short names or another case: a link may be gone or lead elsewhere later.
    home: String,
    /// [`fsutil::place`] of the directory that the home is in. Tells a home that was deleted from one that
    /// cannot be seen: its drive is not mounted, or this is a container or another system.
    #[serde(default)]
    place: Option<String>,
}

/// What has become of the pod of a mark.
enum Found {
    /// With the worktree that it is recorded for.
    Pod(PathBuf),
    Gone,
    /// It cannot be told, and why.
    Unknown(String),
}

impl Origin {
    /// `None` if the path of the home is not Unicode. The mark is then like that of an older version.
    fn new(mark: &Mark, pod: &str, store: &Store) -> Option<Origin> {
        let home = home_of(store);
        Some(Origin {
            mark: mark.id.clone(),
            pod: pod.to_owned(),
            home: home.to_str()?.to_owned(),
            place: place_of(&home),
        })
    }

    /// How the file for this mark begins.
    fn start(mark: &str) -> Vec<u8> {
        format!("{{\"mark\":\"{mark}\"").into_bytes()
    }

    /// `None` also for one that makes no sense.
    fn read(path: &Path) -> Result<Option<Origin>> {
        Ok(read(path)?.and_then(|text| serde_json::from_slice(&text).ok()))
    }

    fn write(&self, path: &Path) -> Result<()> {
        write(path, &serde_json::to_vec(self)?)
    }

    /// Whether the home is that of `store`, however either of them is spelled.
    fn is_of(&self, store: &Store) -> bool {
        let (home, own) = (Path::new(&self.home), home_of(store));
        let same = |own| fsutil::identity(home).is_ok_and(|home| home == own);
        home == own || fsutil::identity(&own).is_ok_and(same)
    }

    /// Looks for the pod. Only reads, and takes no lock of that home.
    fn look(&self) -> Found {
        let home = Path::new(&self.home);
        if !home.is_absolute() {
            return Found::Unknown("that is a path of another system".into());
        }
        if !pod::valid_id(&self.pod) {
            return Found::Unknown(format!("{:?} is not the id of a pod", self.pod));
        }
        let store = Store::of(home);
        match store.meta(&self.pod) {
            Ok(Some(meta)) if meta.mark.as_ref().is_some_and(|m| m.id == self.mark) => {
                return Found::Pod(meta.worktree);
            }
            Ok(Some(_)) => {}
            // Something may still be recorded.
            Ok(None) => match store.ledger_path(&self.pod).try_exists() {
                Ok(false) => {}
                Ok(true) => return Found::Unknown("it has a ledger, but no pod.json".into()),
                Err(e) => return Found::Unknown(e.to_string()),
            },
            Err(e) => return Found::Unknown(format!("{e:#}")),
        }
        // Not there, provided that this is the place that was meant.
        if self.place.is_none() || place_of(home) != self.place {
            let reason = "the home is not where it was. Its drive may not be mounted, or this may be a \
                          container or another system";
            return Found::Unknown(reason.into());
        }
        match fs::read_dir(home).map(|mut entries| entries.next().is_none()) {
            // The directory that a drive is mounted at is there without the drive, too.
            Ok(true) => Found::Unknown("the home is empty. Its drive may not be mounted".into()),
            Ok(false) => Found::Gone,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Found::Gone,
            Err(e) => Found::Unknown(e.to_string()),
        }
    }
}

fn home_of(store: &Store) -> PathBuf {
    worktree::canonical(store.home()).unwrap_or_else(|_| store.home().to_path_buf())
}

fn place_of(home: &Path) -> Option<String> {
    fsutil::place(home.parent()?).ok()
}

/// The worktree has the mark of a pod in another home, and `up` leaves both alone.
#[derive(Debug)]
pub(crate) struct OtherHome {
    pub(crate) home: PathBuf,
    pod: String,
    /// The worktree that the pod is recorded for, or why it cannot be told whether there is one.
    found: Result<PathBuf, String>,
}

impl OtherHome {
    /// Whether the pod is there. Otherwise the user may know better.
    pub(crate) fn is_certain(&self) -> bool {
        self.found.is_ok()
    }
}

impl fmt::Display for OtherHome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (pod, home) = (&self.pod, self.home.display());
        match &self.found {
            Ok(worktree) => write!(
                f,
                "the worktree has a pod in another branchpod home, {home}: {pod} ({})",
                worktree.display()
            ),
            Err(reason) => write!(
                f,
                "the worktree has the mark of pod {pod} in another branchpod home, {home}, and it \
                 cannot be told whether that pod is still there: {reason}"
            ),
        }
    }
}

impl std::error::Error for OtherHome {}

/// Whether pod `pod` of `store` can have the worktree with this git directory. Fails with [`OtherHome`] if
/// its mark is that of a pod in another home, or may be; with `replace` only in the first case.
///
/// Returns what to warn of if it has a mark that does not say where its pod is.
pub(crate) fn check(
    git_dir: &Path,
    store: &Store,
    pod: &str,
    replace: bool,
) -> Result<Option<&'static str>> {
    let Some(text) = read(&git_dir.join(NAME))? else {
        return Ok(None);
    };
    let has_it = |meta: &PodMeta| meta.mark.as_ref().is_some_and(|mark| mark.is(&text));
    if store.meta(pod)?.is_some_and(|meta| has_it(&meta)) {
        return Ok(None);
    }
    let origin = Origin::read(&git_dir.join(ORIGIN_NAME))?;
    let Some(origin) = origin.filter(|o| o.mark.as_bytes() == text.trim_ascii()) else {
        // A worktree that was moved has the mark of a pod with another id.
        let ours = store.list().is_ok_and(|pods| pods.iter().any(has_it));
        return Ok((!ours).then_some(NO_ORIGIN));
    };
    if origin.is_of(store) {
        return Ok(None);
    }
    let found = match origin.look() {
        Found::Gone => return Ok(None),
        Found::Unknown(_) if replace => return Ok(None),
        Found::Unknown(reason) => Err(reason),
        Found::Pod(worktree) => Ok(worktree),
    };
    Err(OtherHome {
        home: origin.home.into(),
        pod: origin.pod,
        found,
    }
    .into())
}

/// Keeps every other `bp`, whatever its home, from judging and writing the mark in `git_dir` meanwhile:
/// the lock of a pod is one of its home. Held only for that moment.
///
/// `None` where the file system has no such locks. Two `up` at the same time may then both go through.
pub(crate) fn lock(git_dir: &Path) -> Result<Option<File>> {
    let until = Instant::now() + LOCK_WAIT;
    loop {
        match fsutil::try_lock_dir(git_dir) {
            Ok(Some(lock)) => return Ok(Some(lock)),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => bail!(
                "cannot lock {}: another branchpod is at work there, or it cannot be written to",
                git_dir.display()
            ),
            Err(e) => {
                let error = e.to_string();
                tracing::debug!(error, "the git directory cannot be locked");
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::git_ok;

    #[test]
    fn only_a_whole_worktree_without_the_mark_is_another_one() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = crate::worktree::canonical(tmp.path()).unwrap();
        let root = outer.join("wt-\u{e9}");
        fs::create_dir(&root).unwrap();
        git_ok(&root, &["init", "-q"]);
        let git = root.join(".git");
        let store = Store::at(outer.join("home"));
        let (mark, other) = (Mark::new("a", &git), Mark::new("b", &git));
        assert!(mark.is_replaced_at(&root), "no mark");
        mark.write("a", &store).unwrap();
        assert!(!mark.is_replaced_at(&root));
        assert!(other.is_replaced_at(&root), "another mark");

        // Without a git directory of its own it is not told, whatever is around it.
        git_ok(&outer, &["init", "-q"]);
        fs::remove_dir_all(&git).unwrap();
        assert!(!mark.is_replaced_at(&root), "no .git");
        fs::create_dir(&git).unwrap();
        assert!(!mark.is_replaced_at(&root), "an empty .git");
        fs::remove_dir(&git).unwrap();
        fs::write(&git, "gitdir: nowhere\n").unwrap();
        assert!(!mark.is_replaced_at(&root), ".git leads nowhere");
        assert!(!mark.is_replaced_at(&outer.join("gone")));
    }

    #[test]
    fn only_the_own_mark_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("home"));
        let dir = tmp.path().join("git");
        fs::create_dir(&dir).unwrap();
        let path = dir.join(NAME);
        let mark = |id: &str| Mark {
            path: path.clone(),
            id: id.into(),
        };
        let left = || fs::read_dir(&dir).unwrap().count();
        let (one, two) = (mark("1"), mark("2"));
        one.remove().unwrap();
        two.write("p", &store).unwrap();
        one.remove().unwrap();
        // As versions up to 0.4.0 compare it.
        assert_eq!(fs::read_to_string(&path).unwrap(), "2\n");
        assert_eq!(left(), 2);
        // Replaced, and no temporary file is left.
        one.write("p", &store).unwrap();
        assert!(one.is_in(&path).unwrap() && !two.is_in(&path).unwrap());
        assert_eq!(left(), 2);
        // Writing it again was interrupted; the other one is somebody else's.
        for (name, text, count) in [
            (NAME, "", 0),
            (NAME, "1", 0),
            (NAME, "2\n", 1),
            (ORIGIN_NAME, "", 0),
            (ORIGIN_NAME, r#"{"ma"#, 0),
            (ORIGIN_NAME, r#"{"mark":"1","po"#, 0),
            (ORIGIN_NAME, r#"{"mark":"2","po"#, 1),
        ] {
            one.write("p", &store).unwrap();
            fs::write(dir.join(format!("{name}.tmp")), text).unwrap();
            one.remove().unwrap();
            assert!(!path.exists());
            assert_eq!(left(), count, "{name} {text}");
        }

        // An older version has removed the mark alone.
        fs::remove_file(dir.join(format!("{ORIGIN_NAME}.tmp"))).unwrap();
        one.write("p", &store).unwrap();
        fs::remove_file(&path).unwrap();
        two.remove().unwrap();
        assert_eq!(left(), 1);
        one.remove().unwrap();
        assert_eq!(left(), 0);

        // The git directory is gone.
        Mark::new("p", &dir.join("gone")).remove().unwrap();
    }

    #[test]
    fn a_locked_directory_is_waited_for_and_nothing_is_left_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path()).unwrap();
        assert!(held.is_some());
        assert!(fsutil::try_lock_dir(dir.path()).unwrap().is_none());
        std::thread::scope(|s| {
            let waiting = s.spawn(|| lock(dir.path()).unwrap().is_some());
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiting.is_finished());
            drop(held);
            assert!(waiting.join().unwrap());
        });
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
