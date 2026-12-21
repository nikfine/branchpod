//! Best-effort diagnostics. Only the CLI dispatch thread writes; no child inherits a writer.
use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::ledger::{Entry, Event, now_ms};
use crate::{fsutil, pod::Store, report::Code};

thread_local! {
    static CURRENT: RefCell<Option<Run>> = const { RefCell::new(None) };
}

struct Run {
    dir: PathBuf,
    id: String,
    file: File,
    broken: bool,
}

/// One user command, after parsing. Logging must never change its exit status or streams.
pub fn logged(dispatch: impl FnOnce() -> ExitCode) -> ExitCode {
    let start = Instant::now();
    if let Ok(store) = Store::open()
        && let Ok(mut run) = Run::start(store.home())
    {
        let argv: Vec<_> = std::env::args_os()
            .skip(1)
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        run.write(json!({"argv": argv, "ts_ms": now_ms()}));
        CURRENT.set(Some(run));
    }
    let code = dispatch();
    if let Some(mut run) = CURRENT.take() {
        // ExitCode has equality but no portable numeric accessor.
        let exit = (0..=u8::MAX).find(|&n| ExitCode::from(n) == code);
        run.write(json!({"exit": exit, "elapsed_ms": start.elapsed().as_millis()}));
        let dir = run.dir.clone();
        drop(run);
        let _ = sweep(&dir);
    }
    code
}

fn emit(value: Value) {
    CURRENT.with_borrow_mut(|run| {
        if let Some(run) = run {
            run.write(value);
        }
    });
}

pub(crate) fn id() -> Option<String> {
    CURRENT.with_borrow(|run| run.as_ref().map(|r| r.id.clone()))
}

pub(crate) fn pod(id: &str) {
    emit(json!({"pod": id}));
}
pub(crate) fn error(code: Code) {
    emit(json!({"error": code}));
}

pub(crate) fn gc_error(pod: Option<&str>, code: Code) {
    emit(json!({"pod": pod, "error": code}));
}

pub(crate) fn record(entry: &Entry) {
    // Never serialize the entry: even its error can quote captured output.
    let op = match entry.event {
        Event::Intent { .. } => "intent",
        Event::Created { .. } => "created",
        Event::Moved { .. } => "moved",
        Event::Failed { .. } => "failed",
        Event::Destroyed => "destroyed",
    };
    emit(json!({"ts_ms": entry.ts_ms, "kind": entry.kind, "name": entry.name, "op": op}));
}

fn header(id: &str) -> String {
    format!("{{\"branchpod_run\":1,\"run_id\":\"{id}\"}}\n")
}

fn valid(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn check_dir(path: &Path, private: bool) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    let mut safe = meta.is_dir();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        safe &= meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & (if private { 0o077 } else { 0o022 }) == 0;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let _ = private;
        safe &= meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            == 0;
    }
    if !safe {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(unix)]
fn create(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

#[cfg(windows)]
fn create(path: &Path) -> io::Result<File> {
    use std::os::windows::{ffi::OsStrExt, io::FromRawHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
    let security = crate::control::Security::current_user_only()?;
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: terminated path, descriptor alive for the call. CREATE_NEW never opens a link.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &security.attributes(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sole owner of the newly created handle.
    let file = unsafe { File::from_raw_handle(handle) };
    // FAT, for example, can accept a security descriptor without enforcing it.
    let mut flags = 0;
    // SAFETY: the file is alive, flags writable, unused outputs null.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    };
    if ok == 0 || flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

impl Run {
    fn start(home: &Path) -> io::Result<Self> {
        let dir = home.join("runs");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(home)?;
        check_dir(home, false)?;
        if let Err(e) = builder.recursive(false).create(&dir)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        check_dir(&dir, true)?;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
        let id = format!("{:032x}", u128::from_le_bytes(bytes));
        let mut file = create(&dir.join(format!("{id}.jsonl")))?;
        // No ownership header before the lock: even a concurrent sweep cannot remove this file.
        file.try_lock()?;
        file.write_all(header(&id).as_bytes())?;
        Ok(Self {
            dir,
            id,
            file,
            broken: false,
        })
    }

    fn write(&mut self, value: Value) {
        if !self.broken
            && self
                .file
                .write_all(format!("{value}\n").as_bytes())
                .is_err()
        {
            // Never append a success trailer to a torn record.
            self.broken = true;
        }
    }
}

/// Called only under the pod lock. Never publish from dispatch: the next holder may already
/// have finished before the first caller gets around to printing its result.
pub(crate) fn outcome(pod: &str, failed: bool) {
    CURRENT.with_borrow(|run| {
        let Some(run) = run else { return };
        let Some(dst) = marker(&run.dir, pod) else {
            return;
        };
        match previous(&dst) {
            Ok(_) if !failed => {
                let _ = fs::remove_file(dst);
                return;
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound && failed => (),
            Err(_) => return,
        }
        let tmp = run.dir.join(format!("{}.tmp", run.id));
        if let Ok(mut file) = create(&tmp) {
            let result = file.write_all(header(&run.id).as_bytes());
            drop(file);
            if result.is_err() || fs::rename(&tmp, dst).is_err() {
                let _ = fs::remove_file(tmp);
            }
        }
    });
}

fn marker(dir: &Path, pod: &str) -> Option<PathBuf> {
    pod.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        .then(|| dir.join(format!("last-{pod}")))
}

fn previous(path: &Path) -> io::Result<String> {
    let file = fsutil::open_regular(path, OpenOptions::new().read(true))?;
    let mut text = String::new();
    file.take(128).read_to_string(&mut text)?;
    let value: Value = serde_json::from_str(&text)?;
    if let Some(id) = value["run_id"].as_str()
        && valid(id)
        && text == header(id)
    {
        return Ok(id.to_owned());
    }
    Err(io::ErrorKind::InvalidData.into())
}

pub(crate) fn incident(pod: &str) -> Option<PathBuf> {
    CURRENT.with_borrow(|run| {
        let dir = &run.as_ref()?.dir;
        let id = previous(&marker(dir, pod)?).ok()?;
        let path = dir.join(format!("{id}.jsonl"));
        owned(&path, &id, Access::Read).ok()?;
        Some(path)
    })
}

enum Access {
    Read,
    Rotate,
}

fn owned(path: &Path, id: &str, access: Access) -> io::Result<File> {
    let mut file = fsutil::open_regular(
        path,
        OpenOptions::new()
            .read(true)
            .write(matches!(access, Access::Rotate)),
    )?;
    match access {
        Access::Read => file.try_lock_shared()?,
        Access::Rotate => file.try_lock()?,
    }
    let expected = header(id);
    let mut bytes = vec![0; expected.len()];
    file.read_exact(&mut bytes)?;
    if bytes != expected.as_bytes() || !fsutil::single_link(path, &file.metadata()?)? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

const DAY: Duration = Duration::from_secs(86400);
const BUDGET: u64 = 16 * 1024 * 1024;

fn sweep(dir: &Path) -> io::Result<()> {
    let path = dir.join("rotate.lock");
    let gate = fsutil::open_regular(
        &path,
        OpenOptions::new().read(true).write(true).create(true),
    )?;
    gate.try_lock()?;
    let meta = gate.metadata()?;
    if meta.len() != 0 || !fsutil::single_link(&path, &meta)? {
        return Ok(());
    }
    // Frequent status polling should not open every retained run every time.
    let now = SystemTime::now();
    if now
        .duration_since(meta.modified()?)
        .is_ok_and(|age| age < Duration::from_secs(60))
    {
        return Ok(());
    }
    gate.set_modified(now)?;
    rotate(dir, now, BUDGET)
}

fn rotate(dir: &Path, now: SystemTime, budget: u64) -> io::Result<()> {
    let mut runs = Vec::new();
    for item in fs::read_dir(dir)?.flatten() {
        let name = item.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".jsonl"))
            .filter(|id| valid(id))
        else {
            continue;
        };
        if let Ok(meta) = item.path().symlink_metadata()
            && meta.is_file()
            && meta.len() >= header(id).len() as u64
            && let Ok(time) = meta.modified()
        {
            runs.push((time, id.to_owned(), item.path()));
        }
    }
    runs.sort_unstable_by_key(|r| std::cmp::Reverse(r.0));
    let mut totals = [0u64; 2];
    for (_, id, path) in runs {
        let Ok(mut file) = owned(&path, &id, Access::Rotate) else {
            continue;
        };
        let meta = file.metadata()?;
        let age = now.duration_since(meta.modified()?).unwrap_or_default();
        let success = successful(&mut file, meta.len())?;
        let total = &mut totals[usize::from(success)];
        *total = total.saturating_add(meta.len());
        let (minimum, maximum) = if success {
            (Duration::ZERO, DAY * 7)
        } else {
            (DAY * 7, DAY * 30)
        };
        if age >= minimum && (age >= maximum || *total > budget) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

fn successful(file: &mut File, size: u64) -> io::Result<bool> {
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(size.saturating_sub(128)))?;
    file.take(128).read_to_end(&mut tail)?;
    let Some(line) = tail
        .strip_suffix(b"\n")
        .and_then(|s| s.rsplit(|&b| b == b'\n').next())
    else {
        return Ok(false);
    };
    Ok(serde_json::from_slice::<Value>(line).is_ok_and(|v| v["exit"] == 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(run: &Run) -> PathBuf {
        run.dir.join(format!("{}.jsonl", run.id))
    }

    #[test]
    fn rotation_protects_active_unknown_and_recent_incidents() {
        let home = tempfile::tempdir().unwrap();
        let run = || Run::start(home.path()).unwrap();
        let active = run();
        let dir = &active.dir;
        let new = dir.join(format!("{}.jsonl", "a".repeat(32)));
        fs::write(&new, "").unwrap(); // between create_new and try_lock
        let other = dir.join(format!("{}.jsonl", "b".repeat(32)));
        fs::write(&other, header(&active.id)).unwrap();
        let mut ok = run();
        ok.write(json!({"exit":0}));
        let success = path(&ok);
        drop(ok);
        let mut failed = run();
        failed.write(json!({"exit":1}));
        let failure = path(&failed);
        drop(failed);
        let mut crash = run();
        crash.file.write_all(b"{\"exit\":0}").unwrap(); // no newline
        let torn = path(&crash);
        drop(crash);
        let now = SystemTime::now();
        rotate(dir, now, 0).unwrap();
        assert!(!success.exists());
        assert!(failure.exists() && torn.exists());
        rotate(dir, now + DAY * 8, u64::MAX).unwrap();
        assert!(failure.exists() && torn.exists());
        rotate(dir, now + DAY * 31, u64::MAX).unwrap();
        assert!(!failure.exists() && !torn.exists());
        assert!(path(&active).exists() && new.exists() && other.exists());
    }

    #[test]
    fn concurrent_status_readers_exclude_only_rotation() {
        let home = tempfile::tempdir().unwrap();
        CURRENT.set(Some(Run::start(home.path()).unwrap()));
        outcome("pod", true);
        let failed = CURRENT.take().unwrap();
        let log = path(&failed);
        let id = failed.id.clone();
        drop(failed);
        CURRENT.set(Some(Run::start(home.path()).unwrap()));
        let reader = owned(&log, &id, Access::Read).unwrap();
        assert_eq!(incident("pod").as_ref(), Some(&log));
        assert!(owned(&log, &id, Access::Rotate).is_err());
        drop(reader);
        assert!(owned(&log, &id, Access::Rotate).is_ok());
        drop(CURRENT.take());
    }

    #[test]
    fn a_late_dispatch_cannot_replace_the_next_lock_holders_outcome() {
        let home = tempfile::tempdir().unwrap();
        let run = || Run::start(home.path()).unwrap();
        CURRENT.set(Some(run()));
        outcome("pod", true);
        let first = CURRENT.take().unwrap();
        CURRENT.set(Some(run()));
        outcome("pod", false);
        drop(CURRENT.take());
        drop(first);
        CURRENT.set(Some(run()));
        assert!(incident("pod").is_none());
        drop(CURRENT.take());
    }

    #[test]
    fn write_failure_never_gets_a_success_trailer() {
        let home = tempfile::tempdir().unwrap();
        let mut run = Run::start(home.path()).unwrap();
        let log = path(&run);
        let writer = std::mem::replace(&mut run.file, File::open(&log).unwrap());
        run.write(json!({"pod":"a"}));
        assert!(run.broken);
        run.file = writer;
        run.write(json!({"exit":0}));
        let expected = header(&run.id);
        drop(run);
        assert_eq!(fs::read_to_string(log).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn private_from_creation_and_no_reuse_of_unsafe_directories() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir().unwrap();
        let run = Run::start(home.path()).unwrap();
        assert_eq!(
            run.file.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let dir = run.dir.clone();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        drop(run);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Run::start(home.path()).is_err());
        let target = tempfile::tempdir().unwrap();
        fs::rename(&dir, home.path().join("old")).unwrap();
        symlink(target.path(), &dir).unwrap();
        assert!(Run::start(home.path()).is_err());
        assert_eq!(fs::read_dir(target.path()).unwrap().count(), 0);
    }
}
