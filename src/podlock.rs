//! The pod lock: one `bp up` / `bp down` / `bp exec` at a time per worktree.
//!
//! IDE hooks may fire `up` and `down` for the same worktree in quick succession; the second one waits
//! for the first instead of racing it over the ledger and the resources.
//!
//! The lock is an OS file lock (`flock` on Unix, `LockFileEx` on Windows) on `locks/<pod id>.lock` in
//! the `bp` home. The OS releases it whenever the holder exits, crashes or is killed, so a lock is
//! never stale and nothing has to detect or take one over. The handle is not inherited by child
//! processes (std opens files close-on-exec / non-inheritable), so a command or service started
//! while the lock is held does not keep it after `bp` exits. (On Unix a child forked by another thread
//! keeps the lock between `fork` and `exec`, so a released lock may stay busy for that moment.)
//!
//! Lock files live outside `pods/<id>/` and are never deleted: removing a lock file while another
//! process waits on it would let that process lock the unlinked file while a third one creates a new
//! file, and both would hold "the" lock at once.
//!
//! Waiting has no timeout: a waiting process cannot tell a long `up` (first image pull, dependency
//! install) from a hung one. Steps have no time limit for the same reason; the waiter reports who
//! holds the lock so that a hung holder can be found and stopped by the user.
//!
//! The lock is not re-entrant: OS file locks conflict between two handles of the same process too,
//! so taking a lock this process already holds would wait forever. It is an error instead.
//!
//! Lock order: the pod lock is taken before the port registry lock, never while holding it.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::fsutil;
use crate::pod::Store;

const HOLDER_VERSION: u32 = 1;

/// Lock files held by this process, to reject re-entrant locking instead of deadlocking.
static HELD: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Who holds a pod lock, as recorded by the holder in `locks/<pod id>.holder`.
///
/// Informational only, for the message a waiting process prints: the lock itself is the OS lock.
/// It is a separate file because Windows locks are mandatory, so a locked file cannot be read by
/// another process. A holder that crashed leaves it behind; the next holder overwrites it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Holder {
    pub(crate) v: u32,
    pub(crate) pid: u32,
    /// The `bp` subcommand holding the lock (`up`, `down`, ...).
    pub(crate) command: String,
    /// When the lock was taken, in seconds since the Unix epoch.
    pub(crate) since: u64,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "branchpod {} (pid {}", self.command, self.pid)?;
        if let Some(secs) = now().checked_sub(self.since) {
            write!(f, ", running for {secs}s")?;
        }
        write!(f, ")")
    }
}

/// A held pod lock; released when dropped.
#[derive(Debug)]
pub(crate) struct PodLock {
    holder: PathBuf,
    since: u64,
    // Kept open for the lifetime of the lock; closing the handle unlocks it.
    _file: File,
    _claim: Claim,
}

// One variable per pod so exec A -> exec B -> down A still sees A. Pod ids contain only
// ASCII letters, digits and hyphens. A marker can only refuse a wait, never grant a lock.
fn marker(id: &str) -> String {
    format!("BRANCHPOD_EXEC_{}", id.replace('-', "_"))
}

impl PodLock {
    pub(crate) fn mark_child(&self, id: &str, cmd: &mut std::process::Command) {
        // The same worktree may be targeted through several BRANCHPOD_HOME directories.
        let key = marker(id);
        let mut chain = std::env::var(&key).unwrap_or_default();
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(&format!("{}:{}", std::process::id(), self.since));
        cmd.env(key, chain);
    }
}

impl Drop for PodLock {
    fn drop(&mut self) {
        // Still locked here (fields are dropped after this body), so this never removes the record
        // of the next holder.
        if check_locks(&self.holder).is_ok() {
            let _ = fs::remove_file(&self.holder);
        }
    }
}

/// This process's claim on a lock file in `HELD`, given up when dropped.
#[derive(Debug)]
struct Claim(PathBuf);

impl Claim {
    fn new(path: &Path) -> Result<Claim> {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if !held.insert(path.to_path_buf()) {
            bail!(
                "{} is already held by this process (the pod lock is not re-entrant)",
                path.display()
            );
        }
        Ok(Claim(path.to_path_buf()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        HELD.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

impl Store {
    pub(crate) fn lock_path(&self, id: &str) -> PathBuf {
        self.home().join("locks").join(format!("{id}.lock"))
    }

    fn holder_path(&self, id: &str) -> PathBuf {
        self.home().join("locks").join(format!("{id}.holder"))
    }

    /// Takes the lock of pod `id` for `command`, waiting as long as another process holds it.
    ///
    /// If the lock is busy, `on_wait` is called once before waiting, with the current holder when
    /// it is known (it may be missing or outdated for a moment right after the lock changes hands).
    /// Taking a lock this process already holds is an error.
    pub(crate) fn lock_pod(
        &self,
        id: &str,
        command: &str,
        on_wait: impl FnOnce(Option<&Holder>),
    ) -> Result<PodLock> {
        let path = self.lock_path(id);
        let claim = Claim::new(&path)?;
        let file = open(&path)?;
        let _lock = tracing::info_span!("lock", registry = "pod", pod = id).entered();
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let holder = self.holder(id);
                if let Ok(value) = std::env::var(marker(id)) {
                    // A descendant can outlive exec. Wait normally for a different holder;
                    // without a readable record we cannot rule out waiting for our parent.
                    if holder.as_ref().is_none_or(|h| {
                        let owner = format!("{}:{}", h.pid, h.since);
                        h.command == "exec" && value.split(',').any(|entry| entry == owner)
                    }) {
                        bail!("cannot wait for pod {id} from inside its own `branchpod exec`");
                    }
                }
                let _wait = tracing::info_span!("lock_wait", registry = "pod", pod = id).entered();
                on_wait(holder.as_ref());
                // `flock` is not restarted after a signal handler installed without `SA_RESTART`.
                loop {
                    match file.lock() {
                        Ok(()) => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("cannot lock {}", path.display()));
                        }
                    }
                }
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
        self.record_holder(id, command, file, claim)
    }

    /// Takes the lock of pod `id` only if it is free right now (for `gc`, which skips busy pods).
    /// Taking a lock this process already holds is an error.
    pub(crate) fn try_lock_pod(&self, id: &str, command: &str) -> Result<Option<PodLock>> {
        let path = self.lock_path(id);
        let claim = Claim::new(&path)?;
        let file = open(&path)?;
        let _lock = tracing::debug_span!("try_lock", registry = "pod", pod = id).entered();
        match file.try_lock() {
            Ok(()) => self.record_holder(id, command, file, claim).map(Some),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("cannot lock {}", path.display()))
            }
        }
    }

    /// Whether some process holds the lock of pod `id` now. Unlike [`Store::try_lock_pod`] it
    /// leaves no trace: a held lock is not touched, and a free one is taken for a moment only,
    /// without becoming its recorded holder. When it cannot tell, the lock counts as held.
    pub(crate) fn is_pod_locked(&self, id: &str) -> bool {
        self.probe_lock(id).unwrap_or(true)
    }

    pub(crate) fn probe_lock(&self, id: &str) -> io::Result<bool> {
        let file = match read_lock_file(&self.lock_path(id)) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// The recorded holder of pod `id`'s lock, if any. Unreadable or damaged records count as none.
    pub(crate) fn holder(&self, id: &str) -> Option<Holder> {
        let file = read_lock_file(&self.holder_path(id)).ok()?;
        serde_json::from_reader(io::BufReader::new(file)).ok()
    }

    fn record_holder(&self, id: &str, command: &str, file: File, claim: Claim) -> Result<PodLock> {
        let holder = self.holder_path(id);
        // The directory may have changed while we waited for the lock.
        check_locks(&holder)?;
        let lock = PodLock {
            holder,
            since: now(),
            _file: file,
            _claim: claim,
        };
        let holder = Holder {
            v: HOLDER_VERSION,
            pid: std::process::id(),
            command: command.to_owned(),
            since: lock.since,
        };
        // Diagnostic, not durable. Only exec needs the record before starting a child:
        // failure to replace a stale holder could make a nested command wait for itself.
        let written = serde_json::to_vec(&holder)
            .map_err(std::io::Error::from)
            .and_then(|bytes| {
                // A stale name can be a link. Never truncate whatever it points at.
                crate::fsutil::remove_file_if_exists(&lock.holder)?;
                File::create_new(&lock.holder)?.write_all(&bytes)
            });
        if let Err(e) = written {
            if command == "exec" {
                return Err(e).context("cannot record exec lock holder");
            }
            // Not `eprintln!`, which panics if stderr cannot be written to.
            let _ = writeln!(
                std::io::stderr(),
                "branchpod: warning: cannot write {}: {e}",
                lock.holder.display()
            );
        }
        Ok(lock)
    }
}

// Check only locks/ itself: the configured home may be reached through a link.
fn check_locks(path: &Path) -> io::Result<()> {
    let dir = path.parent().expect("lock files have a parent");
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("not a lock directory: {}", dir.display()),
        ));
    }
    Ok(())
}

fn read_lock_file(path: &Path) -> io::Result<File> {
    check_locks(path)?;
    fsutil::open_regular(path, OpenOptions::new().read(true))
}

fn open(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    check_locks(path)?;
    fsutil::open_regular(path, OpenOptions::new().create(true).write(true))
        .with_context(|| format!("cannot open {}", path.display()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const POD: &str = "feature-0badc0de";

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        (dir, store)
    }

    /// Polls until the lock is free, so that a regression fails the test instead of hanging it.
    ///
    /// Also needed after dropping a lock in this process: other tests spawn processes concurrently,
    /// and on Unix a child forked while the lock was held keeps it until its `exec`.
    fn wait_free(store: &Store, id: &str) -> PodLock {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(lock) = store.try_lock_pod(id, "test").unwrap() {
                return lock;
            }
            assert!(Instant::now() < deadline, "lock of {id} was never released");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_home_is_allowed_but_a_redirected_locks_directory_is_not() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let alias = tmp.path().join("alias");
        fs::create_dir(&home).unwrap();
        symlink(&home, &alias).unwrap();
        let store = Store::at(alias);
        let lock = store.lock_pod(POD, "up", |_| panic!()).unwrap();
        assert_eq!(store.holder(POD).unwrap().command, "up");
        let dir = home.join("locks");
        let moved = home.join("moved");
        fs::rename(&dir, &moved).unwrap();
        symlink(&moved, &dir).unwrap();
        assert!(store.holder(POD).is_none());
        drop(lock);
        assert!(store.holder_path(POD).exists());
        assert!(store.is_pod_locked(POD));
        assert!(store.lock_pod(POD, "up", |_| panic!()).is_err());
    }

    #[test]
    fn tells_whether_a_pod_is_locked() {
        let (_dir, store) = store();
        assert!(!store.is_pod_locked(POD));
        let lock = store.lock_pod(POD, "up", |_| panic!()).unwrap();
        assert!(store.is_pod_locked(POD));
        assert_eq!(store.holder(POD).unwrap().command, "up");
        drop(lock);
        drop(wait_free(&store, POD));
        assert!(wait_until(|| !store.is_pod_locked(POD)));
        // Asking does not take it.
        drop(wait_free(&store, POD));
    }

    /// See [`wait_free`] on why a lock may stay busy for a moment.
    fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn pods_do_not_block_each_other() {
        let (_dir, store) = store();
        let _a = store.lock_pod("a-00000000", "up", |_| panic!()).unwrap();
        let b = store.try_lock_pod("b-00000000", "up").unwrap();
        assert!(b.is_some());
    }

    #[test]
    fn relocking_in_the_same_process_fails_instead_of_hanging() {
        let (_dir, store) = store();
        let lock = store.lock_pod(POD, "up", |_| panic!()).unwrap();
        let err = store.lock_pod(POD, "down", |_| panic!()).unwrap_err();
        assert!(format!("{err:#}").contains("not re-entrant"), "{err:#}");
        assert!(store.try_lock_pod(POD, "down").is_err());
        // The failed attempts did not disturb the lock or its record.
        assert_eq!(store.holder(POD).unwrap().command, "up");
        drop(lock);
        let _lock = wait_free(&store, POD);
    }

    #[test]
    fn a_stale_holder_link_is_replaced_without_writing_through_it() {
        let (_tmp, store) = store();
        let target = store.home().join("unrelated");
        fs::write(&target, "keep").unwrap();
        let path = store.holder_path(POD);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &path).unwrap();
        #[cfg(windows)]
        fs::hard_link(&target, &path).unwrap();
        let _lock = store.try_lock_pod(POD, "gc").unwrap().unwrap();
        assert_eq!(store.holder(POD).unwrap().command, "gc");
        assert_eq!(fs::read_to_string(target).unwrap(), "keep");
    }

    #[test]
    fn missing_or_damaged_holder_record_is_tolerated() {
        let (_dir, store) = store();
        let lock = store.lock_pod(POD, "up", |_| panic!()).unwrap();
        assert_eq!(store.holder(POD).unwrap().pid, std::process::id());
        fs::write(store.holder_path(POD), b"{").unwrap();
        assert_eq!(store.holder(POD), None);
        drop(lock);
        assert_eq!(store.holder(POD), None);
        // May wait for a moment: see `wait_free`.
        let _lock = store.lock_pod(POD, "down", |_| {}).unwrap();
        assert_eq!(store.holder(POD).unwrap().command, "down");
    }

    #[test]
    fn holder_message_names_command_and_pid() {
        let holder = Holder {
            v: HOLDER_VERSION,
            pid: 4242,
            command: "up".into(),
            since: now() - 5,
        };
        let text = holder.to_string();
        assert!(
            text.starts_with("branchpod up (pid 4242, running for "),
            "{text}"
        );
    }

    // Cross-process tests: the test binary re-runs itself as a lock holder (the ignored test
    // `holder_process` below), so the lock is held by a real separate process.

    const HOME_ENV: &str = "BP_TEST_PODLOCK_HOME";
    const MODE_ENV: &str = "BP_TEST_PODLOCK_MODE";

    /// A child process that is killed when the guard is dropped, also when a test fails early.
    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A process known only by pid (a grandchild), killed when the guard is dropped.
    struct PidGuard(u32);

    impl Drop for PidGuard {
        fn drop(&mut self) {
            let pid = self.0.to_string();
            let _ = if cfg!(windows) {
                Command::new("taskkill").args(["/F", "/PID", &pid]).output()
            } else {
                Command::new("kill").args(["-9", &pid]).output()
            };
        }
    }

    fn spawn_self(test: &str, home: Option<&Path>, mode: &str) -> ChildGuard {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            test,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MODE_ENV, mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        if let Some(home) = home {
            cmd.env(HOME_ENV, home);
        }
        ChildGuard(cmd.spawn().unwrap())
    }

    /// Reads the child's stdout until a line containing `marker`; returns the rest of that line.
    fn wait_line(child: &mut Child, marker: &str) -> String {
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        let prefix = marker.to_owned();
        std::thread::spawn(move || {
            let marker = prefix;
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                // libtest prints the test name on the same line before the output.
                if let Some((_, rest)) = line.split_once(&marker) {
                    let _ = tx.send(rest.trim().to_owned());
                    break;
                }
            }
        });
        rx.recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("child never printed {marker}"))
    }

    #[test]
    fn second_lock_waits_for_the_first() {
        let (dir, store) = store();
        let mut holder = spawn_self(
            "podlock::tests::holder_process",
            Some(dir.path()),
            "release",
        );
        wait_line(&mut holder.0, "BP-LOCKED");

        let home = dir.path().to_path_buf();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (locked_tx, locked_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let store = Store::at(home);
            let lock = store.lock_pod(POD, "down", |holder| {
                let _ = waiting_tx.send(holder.cloned());
            });
            let _ = locked_tx.send(lock.map(|_| ()).map_err(|e| format!("{e:#}")));
        });

        let seen = waiting_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let seen = seen.expect("the holder is recorded");
        assert_eq!(seen.command, "up");
        assert_eq!(seen.pid, holder.0.id());
        assert!(locked_rx.recv_timeout(Duration::from_millis(300)).is_err());

        // Closing its stdin makes the holder release the lock and exit normally.
        drop(holder.0.stdin.take());
        locked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the waiter got the lock")
            .unwrap();
        // Its exit status is not checked: libtest's final output goes to a pipe nobody reads now.
        let _ = holder.0.wait();
        // The waiter dropped its lock again: no record left, the lock file stays.
        assert_eq!(store.holder(POD), None);
        assert!(
            store.lock_path(POD).exists(),
            "lock files are never removed"
        );
    }

    #[test]
    fn lock_is_released_when_the_holder_is_killed() {
        let (dir, store) = store();
        let mut holder = spawn_self("podlock::tests::holder_process", Some(dir.path()), "hold");
        wait_line(&mut holder.0, "BP-LOCKED");

        assert!(store.try_lock_pod(POD, "down").unwrap().is_none());
        let recorded = store.holder(POD).unwrap();
        assert_eq!(recorded.pid, holder.0.id());
        assert_eq!(recorded.command, "up");

        drop(holder);
        let _lock = wait_free(&store, POD);
        // The killed holder left its record behind; the new holder replaced it.
        assert_eq!(store.holder(POD).unwrap().command, "test");
    }

    #[test]
    fn child_processes_do_not_inherit_the_lock() {
        let (dir, store) = store();
        let mut holder = spawn_self("podlock::tests::holder_process", Some(dir.path()), "spawn");
        // Printed only once the grandchild itself reported that it is running.
        let grandchild = PidGuard(wait_line(&mut holder.0, "BP-GRANDCHILD").parse().unwrap());
        drop(holder);

        // The grandchild was started while the lock was held and is still running.
        let _lock = wait_free(&store, POD);
        assert!(crate::admission::usage(&store, &limited()).unwrap().can_up);
        drop(grandchild);
    }

    fn limited() -> crate::config::Config {
        crate::config::Config::parse("version = 1\nmax_pods = 1").unwrap()
    }

    #[test]
    fn before_first_intent_only_a_live_reservation_counts() {
        let (dir, store) = store();
        let mut holder = spawn_self("podlock::tests::holder_process", Some(dir.path()), "hold");
        wait_line(&mut holder.0, "BP-LOCKED");
        let config = limited();
        let usage = crate::admission::usage(&store, &config).unwrap();
        assert_eq!(usage.reason, Some("max_pods"));
        assert_eq!(usage.pods[&crate::pod::pod_id(dir.path())], dir.path());
        let other = dir.path().join("other");
        let id = crate::pod::pod_id(&other);
        let _lock = store.lock_pod(&id, "up", |_| unreachable!()).unwrap();
        let reserve = || crate::admission::reserve(&store, &id, &other, &config);
        assert!(reserve().unwrap_err().is::<crate::admission::Refused>());
        drop(holder);
        let _released = wait_free(&store, POD);
        let _slot = reserve().unwrap();
    }

    /// Not a test by itself: the lock holder process for the cross-process tests.
    #[test]
    #[ignore = "the lock holder process of other tests, which start it themselves"]
    fn holder_process() {
        let Some(home) = std::env::var_os(HOME_ENV) else {
            return;
        };
        let store = Store::at(PathBuf::from(home));
        let lock = store
            .lock_pod(POD, "up", |_| panic!("lock is busy"))
            .unwrap();
        let config = crate::config::Config::parse("version = 1").unwrap();
        let _slot = crate::admission::reserve(
            &store,
            &crate::pod::pod_id(store.home()),
            store.home(),
            &config,
        )
        .unwrap();
        match std::env::var(MODE_ENV).as_deref() {
            Ok("release") => {
                println!("BP-LOCKED");
                // Held until the parent closes our stdin.
                let _ = std::io::stdin().read_to_end(&mut Vec::new());
                drop(lock);
            }
            Ok("spawn") => {
                // Started with the lock held; it must not keep the lock after we are gone.
                let mut sleeper = spawn_self("podlock::tests::sleeper_process", None, "sleep");
                wait_line(&mut sleeper.0, "BP-SLEEPING");
                println!("BP-GRANDCHILD {}", sleeper.0.id());
                // Held until killed by the parent test, which then kills the grandchild.
                std::thread::sleep(Duration::from_secs(120));
            }
            _ => {
                println!("BP-LOCKED");
                // Held until killed by the parent test.
                std::thread::sleep(Duration::from_secs(120));
            }
        }
    }

    /// Not a test by itself: a long-running grandchild for `child_processes_do_not_inherit_the_lock`.
    #[test]
    #[ignore = "a process started by `holder_process`"]
    fn sleeper_process() {
        if std::env::var(MODE_ENV).as_deref() == Ok("sleep") {
            println!("BP-SLEEPING");
            std::thread::sleep(Duration::from_secs(60));
        }
    }
}
