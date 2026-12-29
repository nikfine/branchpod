//! Process groups, sessions and start times on Unix.

use std::fs::File;
use std::io::{self, PipeWriter};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{POLL, ProcId, Program, Tether, identify};

/// The leader of a process group.
pub(crate) struct Tree {
    child: Child,
    #[cfg(target_os = "linux")]
    pub(super) scope: Option<super::scope::Scope>,
}

impl Tree {
    pub(crate) fn spawn(cmd: &mut Command) -> io::Result<Tree> {
        Self::prepare(cmd);
        Self::spawn_prepared(cmd)
    }

    pub(super) fn prepare(cmd: &mut Command) {
        #[cfg(target_os = "linux")]
        {
            let supervisor = std::process::id() as libc::pid_t;
            // SAFETY: setsid and getppid are async-signal-safe; prctl here is just a Linux
            // system call with integer arguments. No allocation or locks after fork.
            unsafe {
                cmd.pre_exec(move || {
                    // setsid also creates the group. Making it a group leader first would fail.
                    if libc::setsid() == -1
                        || libc::prctl(
                            libc::PR_SET_PDEATHSIG,
                            libc::SIGKILL as libc::c_ulong,
                            0 as libc::c_ulong,
                            0 as libc::c_ulong,
                            0 as libc::c_ulong,
                        ) == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    // No signal if the supervisor died between fork and prctl.
                    if libc::getppid() != supervisor {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        cmd.process_group(0);
    }

    pub(super) fn spawn_prepared(cmd: &mut Command) -> io::Result<Tree> {
        cmd.spawn().map(|child| Tree {
            child,
            #[cfg(target_os = "linux")]
            scope: None,
        })
    }

    pub(crate) fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    pub(crate) fn exited(&mut self) -> io::Result<bool> {
        // SAFETY: as in LeaderExit::wait, but leave si_signo zero if still running.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            ) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(info.si_signo != 0)
        }
    }

    pub(crate) fn terminate(&mut self) -> io::Result<()> {
        let group = self.child().id() as libc::pid_t;
        match signal_group(group, libc::SIGKILL) {
            Ok(_) => Ok(()),
            // XNU's killpg1 skips zombies: a group containing only the unreaped
            // leader exists, but has no eligible target, so killpg returns EPERM. It may
            // still contain others: see Tree::gone_by.
            Err(e) if e.raw_os_error() == Some(libc::EPERM) && reaped_and_gone(self.child())? => {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn is_gone(&mut self) -> io::Result<bool> {
        reaped_and_gone(&mut self.child)
    }

    pub(crate) fn leader_exit(&self) -> io::Result<LeaderExit> {
        let pid = self.child.id();
        Ok(LeaderExit {
            pid,
            #[cfg(target_os = "macos")]
            queue: kqueue::register(pid).ok(),
        })
    }

    /// Once the leader is reaped its pid may be reused, so what is left of its tree is then
    /// stopped by its recorded identity, never by the bare pid.
    pub(crate) fn stop(&mut self, leader: ProcId, grace: Duration) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(scope) = &self.scope {
            scope.stop()?;
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.child.try_wait()?.is_none() {
                if Instant::now() >= deadline {
                    return Err(io::Error::other("service leader survived scope stop"));
                }
                thread::sleep(POLL);
            }
            return Ok(());
        }
        if self.child.try_wait().ok().flatten().is_some() {
            stop_recorded_tree(leader, grace)
        } else {
            stop_tree(&mut self.child, grace)
        }
    }
}

fn reaped_and_gone(child: &mut Child) -> io::Result<bool> {
    // try_wait caches the exit status for the caller. After reaping the id may
    // be reused: only probe with signal 0, never retry SIGKILL. EPERM on the
    // probe counts as present, not proof that the group is gone.
    Ok(child.try_wait()?.is_some() && !signal_group(child.id() as libc::pid_t, 0)?)
}

/// A pid of a child of ours.
pub(crate) struct LeaderExit {
    pid: u32,
    #[cfg(target_os = "macos")]
    queue: Option<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "macos")]
mod kqueue;

impl LeaderExit {
    /// Leaves the child a zombie (`WNOWAIT`), so this does not race with who reaps it: that one
    /// gets the status, and if it came first there is no such child any more. Should the pid be
    /// reused for another child just then, this waits for that one, which harms nobody.
    pub(crate) fn wait(self) -> io::Result<()> {
        // Registration can lose to an immediate exit (ESRCH). As on other Unix
        // platforms, waitid also works if no queue could be allocated.
        #[cfg(target_os = "macos")]
        if let Some(queue) = self.queue
            && kqueue::wait(queue).is_ok()
        {
            return Ok(());
        }
        loop {
            // SAFETY: plain data for which zeroes are valid, filled in by the call.
            let done = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if done == 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::ECHILD) => return Ok(()),
                _ => return Err(e),
            }
        }
    }
}

/// `SIGCHLD` may be ignored, which survives `exec`: the system then reaps our children, and their
/// status is lost.
pub(crate) fn collect_exits() -> io::Result<()> {
    // SAFETY: plain system call; no handler is installed.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// No supervisor-wide containment. Linux ties each service leader to its parent at spawn.
pub(crate) fn contain() -> io::Result<()> {
    Ok(())
}

/// A session of its own is all it takes.
pub(crate) fn detached_tether() -> io::Result<Tether> {
    Ok(Tether::Free)
}

pub(crate) fn own_tether() -> io::Result<Tether> {
    Ok(Tether::Free)
}

fn stop_tree(child: &mut Child, grace: Duration) -> io::Result<()> {
    let group = child.id() as libc::pid_t;
    stop_group(group, grace, || {
        // Reap the leader as soon as it exits: a zombie still counts as a group member.
        let _ = child.try_wait();
    })?;
    child.wait().map(drop)
}

pub(crate) fn stop_recorded_tree(leader: ProcId, grace: Duration) -> io::Result<()> {
    match identify(leader.pid) {
        // A pid is not reused while a process group with that id exists: another process
        // with the pid means the group is gone.
        Some(now) if now != leader => return Ok(()),
        // The leader itself, or the leader gone and perhaps members of its group left. (A
        // process that reused the pid and is already a zombie also lands here; signalling a
        // group of that id then reaches nothing that is still running.)
        _ => stop_group(leader.pid as libc::pid_t, grace, || {})?,
    }
    // Unlike stop_tree we cannot reap the leader. SIGKILL may still be in flight, so wait
    // for its files to close before down releases its ports. The group may contain zombies.
    if super::wait_gone(leader, Duration::from_secs(10)) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "service leader did not exit",
        ))
    }
}

/// `SIGTERM` to the group, up to `grace` for it to empty, then `SIGKILL`.
fn stop_group(group: libc::pid_t, grace: Duration, mut reap: impl FnMut()) -> io::Result<()> {
    if !signal_group(group, libc::SIGTERM)? {
        reap();
        return Ok(());
    }
    let deadline = Instant::now() + grace;
    loop {
        reap();
        if !signal_group(group, 0)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            signal_group(group, libc::SIGKILL)?;
            return Ok(());
        }
        thread::sleep(POLL);
    }
}

/// Sends `signal` (0: only checks) to process group `group`; whether the group exists.
pub(super) fn signal_group(group: libc::pid_t, signal: libc::c_int) -> io::Result<bool> {
    // SAFETY: plain system call; `group` > 0, so this never signals our own group or all
    // processes.
    if group <= 0 {
        return Ok(false);
    }
    if unsafe { libc::killpg(group, signal) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        // Exists, but not ours to signal: some member changed its credentials.
        Some(libc::EPERM) if signal == 0 => Ok(true),
        _ => Err(e),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn boot_id() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(text.trim().to_owned())
}

#[cfg(target_os = "macos")]
pub(crate) fn boot_id() -> Option<String> {
    let mut text = [0u8; 64];
    let mut len = text.len();
    // SAFETY: a name that ends with NUL, and a buffer with its length.
    let done = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if done != 0 {
        return None;
    }
    let text = std::ffi::CStr::from_bytes_until_nul(&text).ok()?;
    Some(text.to_str().ok()?.to_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn boot_id() -> Option<String> {
    None
}

pub(crate) fn kill(id: ProcId) -> io::Result<()> {
    if identify(id.pid) != Some(id) {
        return Ok(());
    }
    // SAFETY: plain system call on a pid we just identified.
    if unsafe { libc::kill(id.pid as libc::pid_t, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ESRCH) => Ok(()),
        _ => Err(e),
    }
}

pub(crate) struct Detached(Child);

impl Detached {
    pub(crate) fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Waits for it to exit.
    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.wait()
    }
}

pub(crate) fn spawn_detached(
    program: &Program,
    cwd: &Path,
    stdout: PipeWriter,
    stderr: File,
) -> io::Result<Detached> {
    let mut cmd = Command::new(&program.exe);
    cmd.args(&program.args)
        .env(
            crate::diagnostics::SUPERVISOR_LEVEL,
            crate::diagnostics::level().to_string(),
        )
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    // SAFETY: `setsid` is async-signal-safe, as `pre_exec` requires.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().map(Detached)
}

/// Clock ticks since boot at which the process started (`/proc/<pid>/stat`, field 22).
#[cfg(target_os = "linux")]
pub(crate) fn start_token(pid: u32) -> Option<u64> {
    checked_start_token(pid).ok().flatten()
}

#[cfg(target_os = "linux")]
pub(crate) fn checked_start_token(pid: u32) -> io::Result<Option<u64>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && pid > 1 && pid <= i32::MAX as u32 => {
            // A hidden /proc entry is not proof of death. Signal zero only probes.
            // SAFETY: positive pid, no signal delivered.
            if unsafe { libc::kill(pid as i32, 0) } < 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return Ok(None);
            }
            return Err(e);
        }
        result => result?,
    };
    let invalid = || io::Error::other("invalid process stat");
    // The command name (field 2) is in parentheses and may contain anything, `)` included.
    let (_, rest) = stat.rsplit_once(')').ok_or_else(invalid)?;
    let mut fields = rest.split_whitespace();
    let state = fields.next().ok_or_else(invalid)?;
    // Field 3 describes only the leader. Linux fs/proc/array.c (do_task_stat) samples it
    // before num_threads (field 20). In kernel/exit.c each exiting thread drops its files
    // and runs task work before __exit_signal takes it out of that count. A zombie leader
    // can still have live threads, even indefinitely after pthread_exit.
    let threads: u32 = fields
        .nth(16)
        .and_then(|n| n.parse().ok())
        .ok_or_else(invalid)?;
    if state == "X" || (state == "Z" && threads <= 1) {
        return Ok(None);
    }
    fields
        .nth(1)
        .and_then(|n| n.parse().ok())
        .map(Some)
        .ok_or_else(invalid)
}

/// Start time in microseconds, from `proc_pidinfo`.
#[cfg(target_os = "macos")]
pub(crate) fn start_token(pid: u32) -> Option<u64> {
    checked_start_token(pid).ok().flatten()
}

/// Unlike a status probe, an interrupted start needs evidence of death, not
/// just the absence of a readable identity.
#[cfg(target_os = "macos")]
pub(crate) fn checked_start_token(pid: u32) -> io::Result<Option<u64>> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // XNU bsd/kern/proc_info.c: arg 1 also looks up an exiting process, which disappears
    // from proc_find before its files close but reaches SZOMB afterwards. proc_find_zombref
    // can sleep on P_LIST_WAITING, not on the parent collecting the child: in kern_exit.c
    // wait and waitid clear the flag before sleeping for an exit, and reap wakes contenders.
    // SAFETY: the buffer is a `proc_bsdinfo` of the size passed.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            1,
            (&raw mut info).cast(),
            size,
        )
    };
    if n != size {
        let error = io::Error::last_os_error();
        if n <= 0 && error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(error);
    }
    Ok((info.pbi_status != libc::SZOMB)
        .then_some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec))
}

/// Elsewhere: existence only, no protection against pid reuse.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn start_token(pid: u32) -> Option<u64> {
    // SAFETY: signal 0 only checks that the process exists.
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    alive.then_some(0)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::proc::wait_gone;
    use std::io::BufRead;
    use std::net::{SocketAddr, TcpListener};
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn an_exited_hook_with_no_children_keeps_its_status() {
        let mut tree = Tree::spawn(Command::new("sh").args(["-c", "exit 7"])).unwrap();
        tree.leader_exit().unwrap().wait().unwrap();
        tree.terminate().unwrap();
        assert!(reaped_and_gone(tree.child()).unwrap());
        assert_eq!(tree.child().try_wait().unwrap().unwrap().code(), Some(7));
    }

    #[test]
    fn reaping_the_leader_is_not_proof_that_the_group_is_gone() {
        // Both children are ours, so we can end the member via its handle, not a
        // process group id that may have been reused after the leader was reaped.
        let mut leader = Command::new("cat")
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut member = Command::new("cat")
            .stdin(Stdio::piped())
            .process_group(leader.id() as libc::pid_t)
            .spawn()
            .unwrap();
        assert!(!reaped_and_gone(&mut leader).unwrap());
        drop(leader.stdin.take());
        leader.wait().unwrap();
        assert!(!reaped_and_gone(&mut leader).unwrap());
        drop(member.stdin.take());
        member.wait().unwrap();
        assert!(reaped_and_gone(&mut leader).unwrap());
    }

    #[test]
    fn a_group_is_gone_once_its_last_zombie_is_reaped() {
        let mut leader = Command::new("true").process_group(0).spawn().unwrap();
        let mut member = Command::new("cat")
            .stdin(Stdio::piped())
            .process_group(leader.id() as libc::pid_t)
            .spawn()
            .unwrap();
        drop(member.stdin.take());
        leader.wait().unwrap();
        let mut tree = crate::proc::Tree(Tree {
            child: leader,
            #[cfg(target_os = "linux")]
            scope: None,
        });
        assert!(!tree.gone_by(Instant::now() + Duration::from_millis(200)));
        let reaper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            member.wait().unwrap();
        });
        assert!(tree.gone_by(Instant::now() + Duration::from_secs(10)));
        reaper.join().unwrap();
    }

    #[test]
    #[ignore = "the listening service of other tests"]
    fn listener() {
        let Some(socket) = std::env::var_os("BP_TEST_SOCKET") else {
            return;
        };
        // SAFETY: ignore the graceful stop in this disposable process to exercise SIGKILL.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        let _unix = UnixListener::bind(socket).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        for _ in 0..32 {
            thread::spawn(thread::park);
        }
        println!("\nlistening {}", tcp.local_addr().unwrap());
        thread::sleep(Duration::from_secs(30));
    }

    fn check_close(stop: impl FnOnce(&mut Child, ProcId)) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("listener");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "proc::unix::tests::listener",
                "--ignored",
                "--nocapture",
            ])
            .env("BP_TEST_SOCKET", &socket)
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let addr: SocketAddr = io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|line| line.unwrap().strip_prefix("listening ")?.parse().ok())
            .expect("listener did not start");
        let id = identify(child.id()).unwrap();
        stop(&mut child, id);
        // Neither reap nor retry before checking: both would hide an early return.
        let rebound = TcpListener::bind(addr);
        let connection = UnixStream::connect(socket);
        child.wait().unwrap();
        rebound.unwrap();
        assert_eq!(
            connection.unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
    }

    #[test]
    fn wait_gone_includes_the_last_thread() {
        for _ in 0..32 {
            check_close(|child, id| {
                child.kill().unwrap();
                // Poll without the usual sleep to catch the leader exiting first.
                let deadline = Instant::now() + Duration::from_secs(5);
                while !wait_gone(id, Duration::ZERO) {
                    assert!(Instant::now() < deadline);
                }
            });
        }
    }

    #[test]
    fn stopping_a_recorded_leader_releases_its_port() {
        check_close(|_, id| stop_recorded_tree(id, Duration::ZERO).unwrap());
    }
}
