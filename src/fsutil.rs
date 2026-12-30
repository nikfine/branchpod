//! Small file-system helpers shared by the state files and teardown.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

// Identity of the entry itself, not the target of a link.
#[cfg(unix)]
pub(crate) fn identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata()?;
    Ok((m.dev(), m.ino()))
}

#[cfg(unix)]
pub(crate) fn file_identity(file: &fs::File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

#[cfg(windows)]
pub(crate) fn identity(path: &Path) -> io::Result<(u32, u32, u32)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    file_identity(&f)
}

#[cfg(windows)]
pub(crate) fn file_identity(f: &fs::File) -> io::Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle stays open and info is writable throughout the call.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Tells the directory `dir` from any other that is at its path at another time or on another system, and
/// stays the same after a reboot.
pub(crate) fn place(dir: &Path) -> io::Result<String> {
    let id = identity(dir)?;
    // Without the number of the device, which may be another one after each boot.
    #[cfg(unix)]
    let id = id.1;
    // Inode numbers alone repeat: the root of every ext4 drive has the same.
    let created = dir.symlink_metadata()?.created().ok();
    let created = created.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    Ok(format!("{id:?} {}", created.unwrap_or_default().as_nanos()))
}

/// Takes the lock of the directory `dir` until the file is dropped; `None` if somebody else has it.
/// Leaves nothing behind.
#[cfg(unix)]
pub(crate) fn try_lock_dir(dir: &Path) -> io::Result<Option<fs::File>> {
    let file = fs::File::open(dir)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// A directory cannot be locked, so this is a file in it that nobody else can open meanwhile. The system
/// deletes it with the handle, however the process ends.
#[cfg(windows)]
pub(crate) fn try_lock_dir(dir: &Path) -> io::Result<Option<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE};

    let opened = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .access_mode(GENERIC_WRITE | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(dir.join(".branchpod.lock"));
    match opened {
        Ok(file) => Ok(Some(file)),
        // Access is denied, too, while a file that was closed is being deleted.
        Err(e) if is_transient(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A FIFO can block open itself, before the caller even gets to try_lock. Check both the
/// name and the handle; on Unix also guard against a substitution between the two.
pub(crate) fn open_regular(path: &Path, options: &mut fs::OpenOptions) -> io::Result<fs::File> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("not a regular file: {}", path.display()),
        )
    };
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(invalid()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

#[cfg(unix)]
pub(crate) fn single_link(_: &Path, file: &fs::Metadata) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.nlink() == 1)
}

#[cfg(windows)]
pub(crate) fn single_link(path: &Path, _: &fs::Metadata) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the open file owns the handle and info is writable for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks == 1)
}

/// Writes `bytes` to `dst` atomically and durably: a temporary file next to it, flushed to disk,
/// then renamed over it; on Unix the directory is flushed as well, so the rename survives a crash.
///
/// On Windows the rename fails transiently while another process (an antivirus scanner, the
/// search indexer) briefly holds the destination or the freshly written temporary file open;
/// such failures are retried for a short while instead of surfacing as a random error.
///
/// After a failure the temporary file is removed as far as possible.
pub(crate) fn write_atomic(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    write_through(dst, bytes, |_| {})
}

/// Like [`write_atomic`], for contents only the user may read: on Unix the temporary file, and so
/// `dst`, has mode 0600 from the moment it is created. On Windows both inherit the permissions of
/// their directory.
pub(crate) fn write_atomic_private(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    write_through(dst, bytes, owner_only)
}

fn write_through(
    dst: &Path,
    bytes: &[u8],
    configure: impl FnOnce(&mut fs::OpenOptions),
) -> io::Result<()> {
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = Path::new(&tmp);

    // Never truncate through a link left at the temporary name, or inherit old permissions.
    remove_file_if_exists(tmp)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    configure(&mut options);
    let mut file = options.open(tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|()| retry(|| fs::rename(tmp, dst))) {
        let _ = remove_file_if_exists(tmp);
        return Err(e);
    }

    sync_parent(dst)
}

/// Makes a rename to `path` survive a crash: on Unix its directory is flushed, on Windows there is
/// nothing to do.
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Creates the directory `dir` if needed (not its parents) and, on Unix, closes it to everyone but
/// the user (mode 0700). On Windows it inherits the permissions of its parent. A link is an error,
/// also one to a directory.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(dir)?.is_dir() {
                return Err(e);
            }
        }
        result => result?,
    }
    // Also when it already existed.
    #[cfg(unix)]
    fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// Removes the file `path`; nothing to do if there is none.
pub(crate) fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match retry(|| fs::remove_file(path)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Runs `op`, retrying with backoff (about 2.5 s in all) while it fails with an error that
/// [`is_transient`] attributes to another process briefly holding a file open.
pub(crate) fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut delay = Duration::from_millis(10);
    let mut attempts = 0;
    loop {
        match op() {
            Err(e) if is_transient(&e) && attempts < 8 => {
                attempts += 1;
                std::thread::sleep(delay);
                delay *= 2;
            }
            result => return result,
        }
    }
}

/// Runs `op` a few times (about 0.3 s in all) until it succeeds, for state files that another `bp`
/// may be changing right now.
pub(crate) fn retry_any<T, E>(mut op: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    for delay in [10, 50, 250] {
        if let Ok(value) = op() {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(delay));
    }
    op()
}

/// Whether `e` is what Windows reports while another process holds the file open (or, for a
/// directory, a file inside it or its working directory there). A scanner or indexer does so
/// for a moment; an editor or a dev server until it is closed. Never true on Unix, where open
/// files do not block renaming or removal.
#[cfg(windows)]
pub(crate) fn is_transient(e: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    matches!(
        e.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

#[cfg(not(windows))]
pub(crate) fn is_transient(_: &io::Error) -> bool {
    false
}

/// Makes a file created with `options` readable and writable by its owner only. On Windows it
/// inherits the protection of its directory.
#[cfg(unix)]
pub(crate) fn owner_only(options: &mut fs::OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
}

#[cfg(not(unix))]
pub(crate) fn owner_only(_: &mut fs::OpenOptions) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(!dir.path().join("state.json.tmp").exists());
    }

    #[test]
    fn private_files_replace_whatever_an_interrupted_write_left() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("outputs");
        fs::create_dir(&private).unwrap();
        let path = private.join("env");
        // Readable by others, as an older or foreign file might be.
        fs::write(private.join("env.tmp"), "stale").unwrap();
        fs::write(&path, "stale").unwrap();

        create_private_dir(&private).unwrap();
        write_atomic_private(&path, b"secret").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(fs::read_dir(&private).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&private), mode(&path)), (0o700, 0o600));
        }

        // A file in place of the directory is not one.
        assert!(create_private_dir(&path).is_err());

        remove_file_if_exists(&path).unwrap();
        remove_file_if_exists(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // A directory with something in it cannot be replaced by a file.
        let path = dir.path().join("env");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("x"), "").unwrap();
        assert!(write_atomic_private(&path, b"secret").is_err());
        assert!(path.join("x").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_link_is_not_a_private_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("outputs");
        fs::create_dir(&target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
        }
        #[cfg(windows)]
        junction::create(&target, &link).unwrap();
        assert!(create_private_dir(&link).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "the target is left alone");
        }
    }

    #[cfg(windows)]
    #[test]
    fn sharing_violation_is_transient() {
        assert!(is_transient(&io::Error::from_raw_os_error(32)));
        assert!(!is_transient(&io::Error::from_raw_os_error(2)));
    }
}
