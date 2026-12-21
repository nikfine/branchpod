//! Observe a child's exit without reaping it. Register while the serving thread
//! still owns the unreaped child, before handing the queue to the watcher.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

pub(super) fn register(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: kqueue returns a fresh descriptor on success.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this is the only owner of the new descriptor.
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let change = libc::kevent {
        ident: pid as _,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: ptr::null_mut(),
    };
    // SAFETY: one change and no event buffer; this only registers the filter.
    if unsafe { libc::kevent(fd, &change, 1, ptr::null_mut(), 0, ptr::null()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(queue)
}

pub(super) fn wait(queue: OwnedFd) -> io::Result<()> {
    loop {
        let mut event = std::mem::MaybeUninit::uninit();
        // SAFETY: one writable event slot. The only filter is NOTE_EXIT.
        let n = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                ptr::null(),
            )
        };
        if n == 1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
#[test]
fn exit_event_does_not_collect_status() {
    use std::process::{Command, Stdio};
    let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
    let queue = register(child.id()).unwrap();
    drop(child.stdin.take());
    wait(queue).unwrap();
    assert!(child.wait().unwrap().success());
}
