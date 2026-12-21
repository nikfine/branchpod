//! Optional cgroup v2 containment for Linux. Only the gated child can enter
//! the scope at creation. Never send a numeric PID to a manager that might
//! process the request after both the supervisor and child have died.

mod bus;

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::POLL;
use bus::Bus;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Scope {
    token: String,
    invocation: [u8; 16],
    group: String,
}

fn unit(token: &str) -> io::Result<CString> {
    if token.len() != 16 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid service scope token"));
    }
    Ok(CString::new(format!("branchpod-{token}.scope")).unwrap())
}

// systemd's bus_label_escape: non-alphanumeric bytes and an initial
// digit are written as an underscore followed by two lowercase hex digits.
fn object(label: &str) -> CString {
    use std::fmt::Write;
    let mut path = String::from("/org/freedesktop/systemd1/unit/");
    for (i, b) in label.bytes().enumerate() {
        if b.is_ascii_alphabetic() || (i != 0 && b.is_ascii_digit()) {
            path.push(char::from(b));
        } else {
            write!(path, "_{b:02x}").unwrap();
        }
    }
    CString::new(path).unwrap()
}

fn member(group: &str, name: &str) -> bool {
    group.starts_with('/')
        && group
            .split('/')
            .skip(1)
            .all(|p| !matches!(p, "" | "." | ".."))
        && group.rsplit('/').next() == Some(name)
}

fn populated(group: &str) -> io::Result<bool> {
    let file = format!("/sys/fs/cgroup{group}/cgroup.events");
    let events = fs::read_to_string(file)?;
    for line in events.lines() {
        match line {
            "populated 0" => return Ok(false),
            "populated 1" => return Ok(true),
            _ => {}
        }
    }
    Err(io::Error::other("missing cgroup population count"))
}

pub(crate) fn attach(pid: u32, token: &str) -> io::Result<Option<Scope>> {
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return Ok(None);
    }
    attach_with(pid, token, Bus::connect())
}

fn attach_with(pid: u32, token: &str, connection: io::Result<Bus>) -> io::Result<Option<Scope>> {
    let name = unit(token)?;
    let Ok(bus) = connection else {
        return Ok(None);
    };
    // SAFETY: pidfd_open with no flags returns a new descriptor on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return match io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOSYS | libc::EPERM) => Ok(None),
            _ => Err(io::Error::last_os_error()),
        };
    }
    // SAFETY: the successful call above transferred sole ownership to us.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    // The gate helper is concurrent with spawn. If the child was killed
    // before pidfd_open, the number alone may now identify a stranger.
    // Verify parentage after taking the stable handle, before sending it.
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let parent = stat
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(1))
        .and_then(|field| field.parse::<u32>().ok());
    if parent != Some(std::process::id()) {
        return Err(io::Error::other("scope target is not our child"));
    }
    if !bus.start(&name, fd.as_fd())? {
        return Ok(None);
    }
    // StartTransientUnit returns a job, not proof that the move succeeded.
    let name = name.to_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let groups = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        if let Some(group) = groups.lines().find_map(|line| line.strip_prefix("0::"))
            && member(group, name)
            && populated(group)?
        {
            let invocation = bus.invocation(&object(name))?;
            // Do not record a replacement invocation if the child left while
            // we were looking it up. The supervisor still owns the child.
            if fs::read_to_string(format!("/proc/{pid}/cgroup"))? != groups {
                return Err(io::Error::other("service changed cgroup during start"));
            }
            return Ok(Some(Scope {
                token: token.to_owned(),
                invocation,
                group: group.to_owned(),
            }));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "service did not enter its systemd scope",
            ));
        }
        thread::sleep(POLL);
    }
}

impl Scope {
    pub(super) fn matches_receipt(&self, path: &Path) -> bool {
        path.file_name().and_then(|name| name.to_str())
            == Some(&format!("start-{}.json", self.token))
    }

    /// Without a Child to reap, verify the recorded leader separately: it
    /// could have moved out of the scope before the manager stopped it.
    pub(crate) fn stop_recorded(&self, leader: super::ProcId) -> io::Result<()> {
        self.stop()?;
        if !super::wait_gone(leader, Duration::from_secs(2)) {
            return Err(io::Error::other("service leader survived scope stop"));
        }
        Ok(())
    }

    pub(super) fn stop(&self) -> io::Result<()> {
        let name = unit(&self.token)?;
        if self.invocation == [0; 16] || !member(&self.group, name.to_str().unwrap()) {
            return Err(io::Error::other("invalid service scope"));
        }
        let bus = Bus::connect()?;
        // Address Stop itself by invocation, not just the preceding check. A
        // replacement unit between the two calls must not receive the signal.
        let id: String = self.invocation.iter().map(|b| format!("{b:02x}")).collect();
        let path = object(&id);
        if let Some(owner) = bus.name(&path)? {
            if owner != name {
                return Err(io::Error::other("systemd scope identity changed"));
            }
            bus.stop(&path)?;
        }
        let deadline = Instant::now() + Duration::from_secs(12);
        while bus.name(&path)?.is_some() {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "service scope did not stop",
                ));
            }
            thread::sleep(POLL);
        }
        // A manager that lost the invocation is not evidence that the cgroup
        // emptied. Never stop another invocation, even at the exact same path.
        match populated(&self.group) {
            Ok(false) => Ok(()),
            Ok(true) => Err(io::Error::other("unverified populated service scope")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::metadata("/sys/fs/cgroup/cgroup.controllers").map(drop)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_membership_and_bus_paths() {
        let name = "branchpod-0123456789abcdef.scope";
        assert!(member(&format!("/app.slice/{name}"), name));
        for prefix in ["", "/../", "/./", "/wrong-", "//"] {
            assert!(!member(&format!("{prefix}{name}"), name));
        }
        assert!(!member(&format!("/{name}/other"), name));
        assert!(unit("12345678901234/5").is_err());
        assert_eq!(
            object(name).as_c_str(),
            c"/org/freedesktop/systemd1/unit/branchpod_2d0123456789abcdef_2escope"
        );
        assert_eq!(
            object("0abc").as_c_str(),
            c"/org/freedesktop/systemd1/unit/_30abc"
        );
    }

    #[test]
    fn an_unavailable_manager_releases_the_same_gated_child_without_a_scope() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        let mut gated_pid = None;
        let mut tree = super::super::receipt::gated(cmd, |pid| {
            gated_pid = Some(pid);
            let unavailable = Err(io::Error::from(io::ErrorKind::ConnectionRefused));
            assert!(attach_with(pid, "0123456789abcdef", unavailable)?.is_none());
            Ok(())
        })
        .unwrap();
        let child = tree.child();
        let pid = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(gated_pid, Some(pid));
    }

    #[test]
    #[ignore = "requires a systemd user manager with PIDFDs and cgroup v2"]
    fn linux_scope_invocation_is_not_reused() {
        use std::process::Command;
        let token = crate::control::nonce("scope-test");
        let mut first = Command::new("sleep").arg("45").spawn().unwrap();
        let old = attach(first.id(), &token)
            .unwrap()
            .expect("missing scope support");
        old.stop().unwrap();
        first.wait().unwrap();
        let mut second = Command::new("sleep").arg("45").spawn().unwrap();
        let new = attach(second.id(), &token).unwrap().unwrap();
        assert_ne!(old.invocation, new.invocation);
        assert!(old.stop().is_err());
        assert!(second.try_wait().unwrap().is_none());
        new.stop().unwrap();
        second.wait().unwrap();
    }
}
