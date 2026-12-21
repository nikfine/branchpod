//! A service may outlive its supervisor even before Start has replied.
//! Keep the child on the safe side of exec until its identity is recoverable.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::unix::signal_group;
use super::{POLL, ProcId, Tree, boot_id, identify};
use crate::fsutil;

#[derive(Serialize, Deserialize)]
struct Receipt {
    process: ProcId,
    boot: String,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<super::scope::Scope>,
}

fn boot() -> io::Result<String> {
    boot_id().ok_or_else(|| io::Error::other("cannot identify the current boot"))
}

pub(crate) fn spawn(cmd: Command, path: &Path) -> io::Result<Tree> {
    let boot = boot()?;
    #[cfg(target_os = "linux")]
    let mut scope = None;
    let tree = gated(cmd, |pid| {
        // XNU kern_fork.c keeps p_start across exec, so this is also the
        // identity observed by the supervisor once spawn returns.
        let process = identify(pid).ok_or_else(|| io::Error::other("cannot identify service"))?;
        #[cfg(target_os = "linux")]
        {
            let token = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("start-"))
                .ok_or_else(|| io::Error::other("invalid service receipt name"))?;
            scope = super::scope::attach(pid, token)
                .map_err(|e| io::Error::other(format!("cannot create service scope: {e}")))?;
        }
        let bytes = serde_json::to_vec(&Receipt {
            process,
            boot,
            #[cfg(target_os = "linux")]
            scope: scope.clone(),
        })?;
        fsutil::write_atomic_private(path, &bytes)
    })?;
    #[cfg(target_os = "linux")]
    let tree = {
        let mut tree = tree;
        tree.0.scope = scope;
        tree
    };
    Ok(tree)
}

// Command::spawn waits for exec or an error from pre_exec. The other end must
// therefore run concurrently. Consume the command: its hook borrows raw fds.
pub(super) fn gated(
    mut cmd: Command,
    save: impl FnOnce(u32) -> io::Result<()> + Send,
) -> io::Result<Tree> {
    super::unix::Tree::prepare(&mut cmd);
    let (child, mut writer) = UnixStream::pair()?;
    let fd = child.as_raw_fd();
    let peer = writer.as_raw_fd();
    // SAFETY: only async-signal-safe syscalls and stack data after fork. In
    // particular, discard the inherited writer *before* waiting: supervisor
    // death or a failed helper must give EOF, never an indefinite read.
    unsafe {
        cmd.pre_exec(move || permit(fd, peer));
    }
    thread::scope(|scope| {
        let helper = thread::Builder::new().spawn_scoped(scope, move || {
            let mut pid = [0; 4];
            // No PID if fork or child setup failed. Preserve the spawn error.
            if let Err(e) = writer.read_exact(&mut pid) {
                return if e.kind() == io::ErrorKind::UnexpectedEof {
                    Ok(())
                } else {
                    Err(e)
                };
            }
            save(u32::from_ne_bytes(pid))?;
            writer.write_all(&[1])
        })?;
        let spawned = super::unix::Tree::spawn_prepared(&mut cmd).map(Tree);
        // Even when there was no fork, release the last sender before joining.
        drop(child);
        helper
            .join()
            .map_err(|_| io::Error::other("service receipt writer panicked"))??;
        spawned
    })
}

fn permit(fd: RawFd, peer: RawFd) -> io::Result<()> {
    let mut go = 0u8;
    // SAFETY: these are inherited socket descriptors. Both buffers are valid
    // for the given sizes. Short I/O, interruption or EOF all deny exec.
    unsafe {
        let pid = libc::getpid() as u32;
        if libc::close(peer) != 0
            || libc::write(fd, (&raw const pid).cast(), 4) != 4
            || libc::read(fd, (&raw mut go).cast(), 1) != 1
            || go != 1
            || libc::close(fd) != 0
        {
            return Err(io::Error::from_raw_os_error(libc::ECANCELED));
        }
    }
    Ok(())
}

fn read(path: &Path) -> io::Result<Option<Receipt>> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a regular service receipt"));
    }
    // Another pod's receipt could identify a perfectly valid but unrelated group.
    if metadata.nlink() != 1 {
        return Err(io::Error::other("service receipt has multiple links"));
    }
    let receipt: Receipt = serde_json::from_reader(file)?;
    #[cfg(target_os = "linux")]
    if let Some(scope) = &receipt.scope
        && !scope.matches_receipt(path)
    {
        return Err(io::Error::other(
            "scope does not belong to this start attempt",
        ));
    }
    Ok(Some(receipt))
}

/// Transfer the boot and optional scope together to Created. Never infer them from
/// a PID that could already have exited or a unit name that could be reused.
#[cfg(target_os = "linux")]
pub(crate) fn confirmed(
    path: &Path,
    process: ProcId,
) -> io::Result<(String, Option<super::scope::Scope>)> {
    let receipt = read(path)?.ok_or_else(|| io::Error::other("missing service receipt"))?;
    if receipt.process != process || receipt.boot != boot()? {
        return Err(io::Error::other(
            "service receipt does not match the started process",
        ));
    }
    Ok((receipt.boot, receipt.scope))
}

/// The intent, unlike a committed service, does not establish that exec ever
/// happened. Never infer ownership from a missing leader. Keep the receipt on
/// error for the next down; on success it can be removed with the pod.
pub(crate) fn recover(path: &Path, grace: Duration) -> io::Result<()> {
    let Some(receipt) = read(path)? else {
        return Ok(());
    };

    stop_verified(
        receipt.process,
        &receipt.boot,
        #[cfg(target_os = "linux")]
        receipt.scope.as_ref(),
        grace,
    )
}

/// The same ownership checks apply before and after the start reply is journaled.
pub(crate) fn stop_verified(
    leader: ProcId,
    recorded_boot: &str,
    #[cfg(target_os = "linux")] scope: Option<&super::scope::Scope>,
    grace: Duration,
) -> io::Result<()> {
    let group = leader.pid as libc::pid_t;
    if group <= 1 {
        return Err(io::Error::other("invalid service process group"));
    }
    if recorded_boot != boot()? {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let Some(scope) = scope {
        return scope.stop_recorded(leader);
    }
    for (signal, wait) in [
        (libc::SIGTERM, grace),
        (libc::SIGKILL, Duration::from_secs(10)),
    ] {
        // SAFETY: only queries the process group. Check again on escalation;
        // the identity check and killpg are not atomic.
        let same = super::checked_start_token(leader.pid)? == Some(leader.start);
        if !same || unsafe { libc::getpgid(group) } != group {
            if !same && !signal_group(group, 0)? {
                return Ok(());
            }
            return Err(io::Error::other(format!(
                "cannot verify ownership of service process group {group}; not signalling it"
            )));
        }
        if !signal_group(group, signal)? {
            return Ok(());
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if !signal_group(group, 0)? {
                return Ok(());
            }
            thread::sleep(POLL);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "service process group did not exit",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path()
            .join(format!("start-{}.json", crate::control::nonce("test")))
    }

    #[test]
    fn a_receipt_link_cannot_redirect_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = test_path(&dir);
        std::os::unix::fs::symlink(dir.path().join("missing"), &path).unwrap();
        assert!(recover(&path, Duration::ZERO).is_err());
    }

    #[test]
    fn reject_a_shared_receipt_before_parsing_it() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other-receipt");
        let path = test_path(&dir);
        std::fs::write(&other, b"not JSON").unwrap();
        std::fs::hard_link(&other, &path).unwrap();
        let error = recover(&path, Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("multiple links"), "{error}");
    }

    #[test]
    fn no_exec_without_permission() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        for panic in [false, true] {
            let mut cmd = Command::new("touch");
            cmd.arg(&marker);
            let result = gated(cmd, |_| {
                assert!(!panic, "simulate a lost writer");
                Err(io::Error::other("receipt write failed"))
            });
            assert!(result.is_err());
            assert!(!marker.exists());
        }
    }

    #[test]
    fn failed_setup_and_failed_exec_both_release_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = test_path(&dir);
        let mut cmd = Command::new("true");
        cmd.current_dir(dir.path().join("absent"));
        assert!(spawn(cmd, &path).is_err());
        assert!(!path.exists());
        let Err(error) = spawn(Command::new(dir.path().join("absent")), &path) else {
            panic!("a failed exec must not return a child");
        };
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
        recover(&path, Duration::ZERO).unwrap();
    }

    #[test]
    fn immediate_exit_keeps_the_status_and_leaves_no_group_to_signal() {
        let dir = tempfile::tempdir().unwrap();
        let path = test_path(&dir);
        let mut tree = spawn(Command::new("true"), &path).unwrap();
        let exit = tree.leader_exit().unwrap();
        exit.wait().unwrap();
        assert!(tree.child().wait().unwrap().success());
        assert!(path.exists());
        recover(&path, Duration::ZERO).unwrap();
    }

    #[test]
    fn never_signal_a_leaderless_group_by_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = test_path(&dir);
        // Both children must be in our session so the second can join the first.
        let mut leader = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let receipt = Receipt {
            process: identify(leader.id()).unwrap(),
            boot: boot().unwrap(),
            #[cfg(target_os = "linux")]
            scope: None,
        };
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let mut member = Command::new("sleep")
            .arg("30")
            .process_group(leader.id() as _)
            .spawn()
            .unwrap();
        leader.kill().unwrap();
        leader.wait().unwrap();
        let err = recover(&path, Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("ownership"));
        assert!(member.try_wait().unwrap().is_none());
        member.kill().unwrap();
        member.wait().unwrap();
    }

    #[test]
    fn lost_reply_checks_identity_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = test_path(&dir);
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut tree = spawn(cmd, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let mut wrong: Receipt = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(identify(tree.child().id()), Some(wrong.process));
        wrong.process.start ^= 1;
        #[cfg(target_os = "linux")]
        {
            wrong.scope = None;
        }
        fsutil::write_atomic_private(&path, &serde_json::to_vec(&wrong).unwrap()).unwrap();
        let err = recover(&path, Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("ownership"));
        assert!(tree.child().try_wait().unwrap().is_none());
        fsutil::write_atomic_private(&path, &bytes).unwrap();
        // In production the orphan is reaped by the system.
        let reaper = thread::spawn(move || tree.child().wait().unwrap());
        recover(&path, Duration::from_secs(2)).unwrap();
        assert!(!reaper.join().unwrap().success());
        recover(&path, Duration::ZERO).unwrap();
    }
}
