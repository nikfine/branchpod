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
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::pod::{PodMeta, Store};
use crate::worktree::{self, Worktree};
use crate::{control, fsutil};

/// Git looks for refs in this directory, too: a name with a leading dot cannot be one.
const NAME: &str = ".branchpod";

/// A file of its own: versions up to 0.4.0 compare the whole mark with the id.
const ORIGIN_NAME: &str = ".branchpod-home";

/// More than any path needs. What is longer is not ours, and is not read to its end.
const MAX_LEN: u64 = 64 << 10;

/// For another `bp up` to judge and write a mark.
const LOCK_WAIT: Duration = Duration::from_secs(10);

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
    /// been moved since.
    pub(crate) fn renew_origin(&self, pod: &str, store: &Store) -> Result<()> {
        let path = self.origin_path();
        let Some(origin) = Origin::new(self, pod, store) else {
            return Ok(());
        };
        if Origin::read(&path)?.as_ref() == Some(&origin) {
            return Ok(());
        }
        let _lock = lock(&self.git_dir())?;
        if self.is_in(&self.path)? {
            origin.write(&path)?;
        }
        Ok(())
    }

    /// Whether `wt` has this mark; `None` if it has none.
    pub(crate) fn is_on(&self, wt: &Worktree) -> Result<Option<bool>> {
        Ok(read(&wt.git_dir()?.join(NAME))?.map(|text| self.is(&text)))
    }

    /// A mark inside a missing worktree went with it. Never follow its path back into a new one.
    pub(crate) fn inside(&self, root: &Path) -> bool {
        // The mark can cross the Windows length threshold even when the root does not.
        self.path
            .ancestors()
            .any(|p| dunce::simplified(p) == dunce::simplified(root))
    }

    /// Removes the mark; nothing to do if it is gone, or another one is in its place. Takes the [`lock`].
    pub(crate) fn remove(&self) -> Result<()> {
        self.clear(false)
    }

    /// Instead of [`Mark::remove`] for a pod with a caution whose `up` did not finish: it stopped at the first
    /// name that was taken, so more may be left of the other pod than its teardown has removed. Without its
    /// home the mark is one that says nothing but that, to the next `up` in any home. A pod that is whole
    /// takes it along in the end.
    pub(crate) fn leave(&self) -> Result<()> {
        self.clear(true)
    }

    fn clear(&self, only_origin: bool) -> Result<()> {
        let _lock = lock(&self.git_dir())?;
        // Of a write that was interrupted, maybe halfway. The second file is written under the lock only.
        let tmp = self.path.with_file_name(format!("{NAME}.tmp"));
        if fs::read(&tmp).is_ok_and(|text| self.id.as_bytes().starts_with(text.trim_ascii())) {
            let _ = fsutil::remove_file_if_exists(&tmp);
        }
        let _ = remove(&self.path.with_file_name(format!("{ORIGIN_NAME}.tmp")));
        if !only_origin && self.is_in(&self.path)? {
            remove(&self.path)?;
        }
        // Last: as long as the mark is there, it can be told whose it is.
        let origin = self.origin_path();
        if Origin::read(&origin)?.is_some_and(|origin| origin.mark == self.id) {
            remove(&origin)?;
        }
        Ok(())
    }

    fn git_dir(&self) -> PathBuf {
        self.path.with_file_name("")
    }

    fn origin_path(&self) -> PathBuf {
        self.path.with_file_name(ORIGIN_NAME)
    }

    fn is_in(&self, path: &Path) -> Result<bool> {
        Ok(read(path)?.is_some_and(|text| self.is(&text)))
    }

    /// Whether the mark is where it was written, and the same one at `path` came there with a copy.
    fn is_copied_to(&self, path: &Path) -> bool {
        self.is_in(&self.path).is_ok_and(|on| on)
            && matches!((fsutil::identity(&self.path), fsutil::identity(path)), (Ok(a), Ok(b)) if a != b)
    }

    fn is(&self, text: &[u8]) -> bool {
        text.trim_ascii() == self.id.as_bytes()
    }
}

/// `None` if there is no such file.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let start = || {
        let mut text = Vec::new();
        File::open(path)?.take(MAX_LEN).read_to_end(&mut text)?;
        Ok(text)
    };
    match fsutil::retry(start) {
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
    mark: String,
    pod: String,
    /// Without links, short names or another case: a link may be gone or lead elsewhere later.
    home: String,
    /// The user has said that the pod is gone for good, see [`discard`]. That is asked once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    given_up: bool,
}

impl Origin {
    /// `None` if the path of the home is not Unicode. The mark is then like that of an older version.
    fn new(mark: &Mark, pod: &str, store: &Store) -> Option<Origin> {
        Some(Origin {
            mark: mark.id.clone(),
            pod: pod.to_owned(),
            home: home_of(store).to_str()?.to_owned(),
            given_up: false,
        })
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

    /// The pod, `None` if it is gone, or why that cannot be told. Only reads, and takes no lock of that home.
    fn look(&self) -> Result<Option<PodMeta>, String> {
        let store = Store::of(Path::new(&self.home));
        if let Some(meta) = store.meta(&self.pod).map_err(|e| format!("{e:#}"))? {
            let is_it = meta.mark.as_ref().is_some_and(|m| m.id == self.mark);
            return Ok(is_it.then_some(meta));
        }
        // A home that had a pod keeps this directory. Without it, that may be anything.
        match fs::read_dir(store.home().join("pods")) {
            Ok(_) if store.ledger_path(&self.pod).exists() => {
                Err("it has a ledger, but no pod.json".into())
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(
                "there are no pods at that path. The home may have been deleted or moved, its drive may \
                 not be mounted, or this may be a container or another system"
                    .into(),
            ),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn home_of(store: &Store) -> PathBuf {
    worktree::canonical(store.home()).unwrap_or_else(|_| store.home().to_path_buf())
}

/// The worktree has the mark of a pod in another home, and `bp` leaves both alone.
#[derive(Debug)]
pub(crate) struct OtherHome {
    pub(crate) home: PathBuf,
    pod: String,
    /// The worktree that the pod is recorded for, or why it cannot be told whether there is one: the user
    /// may know better.
    pub(crate) found: Result<PathBuf, String>,
    /// What to think of before that pod is taken down: it has, or may have, taken the place of the one of
    /// this home. Without it, a pod of this home should be of an earlier worktree.
    pub(crate) caution: Option<&'static str>,
    /// Where this home has a pod, too, if that was about to be taken down.
    pub(crate) stale: Option<PathBuf>,
}

const MADE_OVER: &str = "that pod was made over the mark of an earlier one, perhaps the one of this home: its \
                         teardown may remove the containers of the earlier one, with their data. Save that \
                         first";
const MAY_BE_OVER: &str = "that pod may have been made over the one of this home: its teardown may then \
                           remove the containers of this one, with their data. Save that first";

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

/// Around an error that kept a teardown from looking whose mark the worktree has.
#[derive(Debug)]
pub(crate) struct Unread;

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("nothing was removed, as the mark of the worktree could not be looked at")
    }
}

/// Whether a pod of `store` can have the worktree with this git directory. Fails with [`OtherHome`] if its
/// mark is that of a pod in another home, or may be; with `replace` only in the first case.
///
/// Returns what to think of before `bp down` if the mark is passed over and that pod may have left
/// something. With one home that is so only if everything in it is gone.
pub(crate) fn check(git_dir: &Path, store: &Store, replace: bool) -> Result<Option<String>> {
    let path = git_dir.join(NAME);
    let Some(text) = read(&path)? else {
        return Ok(None);
    };
    // Whatever its id: the worktree may have been moved. And before the origin, as the home may be, too.
    let has_it = |meta: &PodMeta| meta.mark.as_ref().is_some_and(|mark| mark.is(&text));
    if store.list().is_ok_and(|pods| pods.iter().any(has_it)) {
        return Ok(None);
    }
    let origin = Origin::read(&git_dir.join(ORIGIN_NAME))?;
    let Some(origin) = origin.filter(|o| o.mark.as_bytes() == text.trim_ascii()) else {
        let caution = "the worktree had the mark of another pod, which does not say in which branchpod \
                       home that is. If you use another BRANCHPOD_HOME as well, look for the pod there \
                       first: a teardown in this home may remove its containers, with their data";
        return Ok(Some(caution.into()));
    };
    let own = origin.is_of(store);
    let copied = |meta: &PodMeta| meta.mark.as_ref().is_some_and(|m| m.is_copied_to(&path));
    let (found, caution) = match origin.look() {
        Ok(Some(meta)) if own || copied(&meta) => return Ok(None),
        Ok(None) if own => return Ok(None),
        Ok(Some(meta)) => (Ok(meta.worktree), meta.caution.map(|_| MADE_OVER)),
        Err(reason) if !own && !replace && !origin.given_up => (Err(reason), None),
        Ok(None) | Err(_) => {
            return Ok(Some(format!(
                "the worktree had the mark of another pod, {} in the branchpod home {}, which was not \
                 found there. Look for its containers first: a teardown in this home may remove them, \
                 with their data",
                origin.pod, origin.home
            )));
        }
    };
    Err(OtherHome {
        home: origin.home.into(),
        pod: origin.pod,
        found,
        caution,
        stale: None,
    }
    .into())
}

/// Before pod `meta` is taken down, or somebody is told to do that. Fails with [`OtherHome`] if the mark is
/// not its own and there is, or may be, a pod in another home now: its containers have the same names.
///
/// Returns whether the worktree is another one now (`false` if that is not certain, as for what a `git
/// worktree remove` that failed halfway left), and what the user has to think of first.
pub(crate) fn before_down(store: &Store, meta: &PodMeta) -> Result<(bool, Option<String>)> {
    let wt = Worktree {
        root: meta.worktree.clone(),
        main_checkout: None,
    };
    let there = wt.is_there();
    let git_dir = match &meta.mark {
        _ if there => wt.git_dir()?,
        // That of a worktree that is gone may still be there.
        Some(mark) => mark.git_dir(),
        None => return Ok((false, None)),
    };
    // Its own record first: that of another pod in this home may be damaged.
    let mark = meta.mark.as_ref();
    let on = mark.map(|m| m.is_in(&git_dir.join(NAME))).transpose()?;
    let mut checked = match on {
        Some(true) => Ok(None),
        _ => check(&git_dir, store, false),
    };
    if let Err(Some(other)) = checked.as_mut().map_err(|e| e.downcast_mut::<OtherHome>()) {
        if !there && other.pod != meta.id {
            // By now the git directory is that of a worktree at another path.
            return Ok((false, meta.caution.clone()));
        }
        if other.found.is_err() || on.is_none() {
            other.caution.get_or_insert(MAY_BE_OVER);
        }
        other.stale = Some(meta.worktree.clone());
    }
    let caution = checked?.or_else(|| meta.caution.clone());
    Ok((there && on == Some(false), caution))
}

/// For `up --replace-mark` where `meta` is the pod of an earlier worktree: `down` has to come first, and
/// would stop at the mark that is there now. That stays, as the `up` after it has to give the caution again,
/// but keeps nobody off any more, unless its pod is found after all.
pub(crate) fn discard(git_dir: &Path, store: &Store, meta: &PodMeta) -> Result<()> {
    let _lock = lock(git_dir)?;
    if let caution @ Some(_) = check(git_dir, store, true)? {
        store.write_meta(&PodMeta {
            caution,
            ..meta.clone()
        })?;
        let path = git_dir.join(ORIGIN_NAME);
        if let Some(mut origin) = Origin::read(&path)? {
            origin.given_up = true;
            origin.write(&path)?;
        }
    }
    Ok(())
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
            Err(_) => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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
        let replaced = |mark: &Mark, root: &Path| {
            let meta = json!({ "v": 1, "id": "p", "worktree": root, "mark": mark });
            let meta = serde_json::from_value(meta).unwrap();
            before_down(&store, &meta).unwrap().0
        };
        assert!(replaced(&mark, &root), "no mark");
        mark.write("a", &store).unwrap();
        assert!(!replaced(&mark, &root));
        assert!(replaced(&other, &root), "another mark");

        // Without a git directory of its own it is not told, whatever is around it.
        git_ok(&outer, &["init", "-q"]);
        fs::remove_dir_all(&git).unwrap();
        assert!(!replaced(&mark, &root), "no .git");
        fs::create_dir(&git).unwrap();
        assert!(!replaced(&mark, &root), "an empty .git");
        fs::remove_dir(&git).unwrap();
        fs::write(&git, "gitdir: nowhere\n").unwrap();
        assert!(!replaced(&mark, &root), ".git leads nowhere");
        assert!(!replaced(&mark, &outer.join("gone")));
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
        ] {
            one.write("p", &store).unwrap();
            fs::write(dir.join(format!("{name}.tmp")), text).unwrap();
            one.remove().unwrap();
            assert!(!path.exists());
            assert_eq!(left(), count, "{name} {text}");
        }

        // Left without its home, any number of times, and never that of another one.
        one.write("p", &store).unwrap();
        fs::write(dir.join(format!("{NAME}.tmp")), "1").unwrap();
        for mark in [&two, &one, &one] {
            mark.leave().unwrap();
            assert!(one.is_in(&path).unwrap());
            assert_eq!(left(), if mark.id == "2" { 3 } else { 1 });
        }

        // An older version has removed the mark alone.
        one.write("p", &store).unwrap();
        fs::remove_file(&path).unwrap();
        two.remove().unwrap();
        assert_eq!(left(), 1);
        one.remove().unwrap();
        assert_eq!(left(), 0);

        // The git directory is gone.
        Mark::new("p", &dir.join("gone")).remove().unwrap();
    }

    /// Killed in between, the mark would be there without its home.
    #[test]
    fn a_mark_is_not_written_without_its_home() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("home"));
        fs::create_dir(dir.path().join(ORIGIN_NAME)).unwrap();
        let mark = Mark::new("p", dir.path());
        mark.write("p", &store).unwrap_err();
        assert!(!dir.path().join(NAME).exists());
    }

    /// Where the file system tells more than the path does.
    #[test]
    fn homes_are_compared_by_what_they_are() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["home", "other"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let origin = |home: PathBuf| Origin {
            mark: "1".into(),
            pod: "p".into(),
            home: home.to_str().unwrap().into(),
            given_up: false,
        };
        let store = Store::at(dir.path().join("home"));
        assert!(origin(dir.path().join("other").join("..").join("home")).is_of(&store));
        assert!(!origin(dir.path().join("other")).is_of(&store));
    }

    #[test]
    fn a_mark_is_removed_or_left_under_the_lock() {
        for (change, left) in [(Mark::leave as fn(&Mark) -> _, 1), (Mark::remove, 0)] {
            let dir = tempfile::tempdir().unwrap();
            let mark = Mark::new("p", dir.path());
            mark.write("p", &Store::at(dir.path().join("home")))
                .unwrap();
            let held = lock(dir.path()).unwrap();
            std::thread::scope(|s| {
                let changing = s.spawn(|| change(&mark));
                std::thread::sleep(Duration::from_millis(50));
                assert!(mark.path.exists() && mark.origin_path().exists());
                drop(held);
                changing.join().unwrap().unwrap();
            });
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), left);
            // Its git directory is gone.
            change(&Mark::new("p", &dir.path().join("gone"))).unwrap();
        }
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
