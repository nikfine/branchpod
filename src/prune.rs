//! Explicit cleanup outside the ledger. A scan is never a deletion plan.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::pod::{self, Store, same_path};
use crate::worktree::{canonical, normalize, reject_placeholder, run_git};
use crate::{files, fsutil, inuse};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum Proof {
    LinksOnly,
    DeadGitfile { gitdir: PathBuf },
    Forced,
}

#[derive(Serialize)]
pub(crate) struct Candidate {
    pub(crate) path: PathBuf,
    #[serde(flatten)]
    proof: Proof,
}

impl Candidate {
    pub(crate) fn description(&self) -> &'static str {
        match self.proof {
            Proof::LinksOnly => "links and empty directories only",
            Proof::DeadGitfile { .. } => {
                "missing worktree registration; all contents including edits"
            }
            Proof::Forced => "no proof; all contents including edits",
        }
    }
}

fn contains(root: &Path, path: &Path) -> bool {
    path.ancestors().any(|p| same_path(root, p))
}

fn exists(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn git_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
}

// Also recognize bare and separate git dirs, and the per-worktree admin directory.
fn admin(path: &Path) -> io::Result<bool> {
    Ok(git_name(path)
        || (exists(&path.join("HEAD"))?
            && (exists(&path.join("commondir"))?
                || (exists(&path.join("objects"))? && exists(&path.join("refs"))?))))
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
        cmd.env_remove(key);
    }
    run_git(cmd, dir, args)
}

fn common_dir(repo: &Path) -> Result<PathBuf> {
    let actual = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    canonical(Path::new(actual.trim_end_matches(['\r', '\n'])))
}

fn registrations(repo: &Path) -> Result<Vec<PathBuf>> {
    let list = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    ensure!(
        list.starts_with("worktree "),
        "unexpected git worktree list"
    );
    let paths = list
        .split('\0')
        .filter_map(|s| s.strip_prefix("worktree "))
        .map(|path| normalize(Path::new(path)))
        .collect::<Result<Vec<_>>>()?;
    // Git can exit successfully after silently skipping unreadable registrations.
    // Independently enumerate the admin directories and verify each backlink.
    let worktrees = common_dir(repo)?.join("worktrees");
    if exists(&worktrees)? {
        ensure!(
            worktrees.symlink_metadata()?.is_dir(),
            "not a worktrees directory"
        );
        for entry in fs::read_dir(&worktrees)
            .with_context(|| format!("cannot list {}", worktrees.display()))?
        {
            let dir = entry?.path();
            let file = dir.join("gitdir");
            ensure!(
                dir.symlink_metadata()?.is_dir() && file.symlink_metadata()?.is_file(),
                "invalid worktree registration: {}",
                dir.display()
            );
            let text = fs::read_to_string(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let path = dir.join(text.trim_end_matches(['\r', '\n']));
            ensure!(
                path.ends_with(".git"),
                "invalid backlink: {}",
                file.display()
            );
            let root = normalize(path.parent().context("missing worktree path")?)?;
            ensure!(
                paths.iter().any(|p| same_path(p, &root)),
                "git omitted a registration: {}",
                root.display()
            );
        }
    }
    Ok(paths)
}

fn unregistered(root: &Path, paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        ensure!(
            !contains(root, path),
            "registered checkout: {}",
            path.display()
        );
    }
    Ok(())
}

fn dead_gitfile(file: &Path, original: &Path) -> Result<Proof> {
    let text = fs::read_to_string(file)?;
    let value = text
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("gitdir: ")
        .filter(|s| !s.contains(['\n', '\r', '\0']) && !s.is_empty())
        .context("unrecognized .git file")?;
    // Resolve leading .. against the original location even after it has moved.
    let mut base = original;
    let mut relative = Path::new(value).components();
    while let Some(part) = relative.clone().next() {
        match part {
            std::path::Component::CurDir => (),
            std::path::Component::ParentDir => base = base.parent().context("gitdir above root")?,
            _ => break,
        }
        relative.next();
    }
    ensure!(
        !relative
            .clone()
            .any(|part| part == std::path::Component::ParentDir),
        "unsupported gitdir: .. after a directory name"
    );
    let gitdir = base.join(relative.as_path());
    ensure!(
        !contains(original, &gitdir),
        "gitdir depends on the directory being removed"
    );
    let worktrees = gitdir.parent().context("invalid gitdir")?;
    let common = worktrees.parent().context("missing common git directory")?;
    ensure!(
        gitdir.file_name().is_some()
            && worktrees.ends_with("worktrees")
            && common.ends_with(".git"),
        "not a linked worktree gitfile"
    );
    let repo = common.parent().context("missing main checkout")?;
    ensure!(common.symlink_metadata()?.is_dir(), "not a .git directory");
    ensure!(
        same_path(&canonical(common)?, &common_dir(repo)?),
        "wrong common git directory"
    );
    ensure!(!exists(&gitdir)?, "worktree gitdir still exists");
    unregistered(original, &registrations(repo)?)?;
    Ok(Proof::DeadGitfile { gitdir })
}

// A scan reads these once for siblings. Removal refreshes them under the pod lock.
struct Guards {
    cwd: PathBuf,
    home: PathBuf,
    state: PathBuf,
    registered: Vec<PathBuf>,
    pods: Vec<pod::PodMeta>,
}

impl Guards {
    fn load(store: &Store, parent: &Path) -> Result<Self> {
        let cwd = canonical(&std::env::current_dir()?)?;
        let home = directories::BaseDirs::new().context("cannot locate home")?;
        let mut repos = Vec::new();
        for start in [cwd.as_path(), parent] {
            for dir in start.ancestors() {
                if !repos.contains(&dir) && (exists(&dir.join(".git"))? || admin(dir)?) {
                    repos.push(dir);
                }
            }
        }
        let mut registered = Vec::new();
        for repo in repos {
            registered.extend(registrations(repo)?);
        }
        Ok(Self {
            cwd,
            home: normalize(home.home_dir())?,
            state: normalize(store.home())?,
            registered,
            pods: store.read_pods(true)?,
        })
    }

    fn check(&self, store: &Store, root: &Path) -> Result<()> {
        ensure!(
            !contains(root, &self.cwd)
                && !contains(root, &self.home)
                && !contains(root, &self.state)
                && !contains(&self.state, root),
            "protected directory: {}",
            root.display()
        );
        for dir in root.ancestors().skip(1) {
            ensure!(!admin(dir)?, "inside a git directory: {}", dir.display());
        }
        unregistered(root, &self.registered)?;
        for meta in &self.pods {
            ensure!(
                !contains(root, &meta.worktree) && !contains(&meta.worktree, root),
                "pod {}: use branchpod down",
                meta.id
            );
        }
        ensure!(
            !exists(&store.ledger_path(&pod::pod_id(root)))?,
            "pod ledger exists: use branchpod down"
        );
        Ok(())
    }
}

// Always inspect the whole tree, even with --force: a nested repository is a veto.
fn inspect(tree: &Path, original: &Path, force: bool) -> Result<Proof> {
    inspect_with(tree, original, force, mount_id)
}

fn inspect_with<M: Eq>(
    tree: &Path,
    original: &Path,
    force: bool,
    mount: impl Fn(&Path) -> Result<M>,
) -> Result<Proof> {
    let parent_mount = mount(tree.parent().context("no parent directory")?)?;
    let check_mount = |path: &Path| -> Result<()> {
        ensure!(
            mount(path)? == parent_mount,
            "refusing to cross a mount at {}",
            path.display()
        );
        Ok(())
    };
    check_mount(tree)?;
    let mut pending = vec![tree.to_owned()];
    let mut proof = None;
    let mut links = false;
    let mut files = false;
    while let Some(dir) = pending.pop() {
        ensure!(
            dir.symlink_metadata()?.is_dir() && !admin(&dir)?,
            "not an ordinary directory: {}",
            dir.display()
        );
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let meta = path.symlink_metadata()?;
            // Linux can bind-mount a single file as well as a directory. Never statfs a link.
            if !meta.is_symlink() && (meta.is_dir() || cfg!(target_os = "linux")) {
                check_mount(&path)?;
            }
            if git_name(&path) {
                ensure!(
                    dir == tree && path.ends_with(".git") && meta.is_file() && proof.is_none(),
                    "protected .git: {}",
                    path.display()
                );
                proof = Some(dead_gitfile(&path, original)?);
            } else if meta.is_symlink() {
                links = true;
            } else if meta.is_dir() {
                pending.push(path);
            } else {
                files = true;
            }
        }
    }
    if let Some(proof) = proof {
        return Ok(proof);
    }
    if links && !files {
        return Ok(Proof::LinksOnly);
    }
    ensure!(
        force,
        "no proof of a dead worktree; --force would include all files"
    );
    Ok(Proof::Forced)
}

fn directory(path: &Path) -> Result<PathBuf> {
    reject_placeholder(path.as_os_str())?;
    // Strip trailing separators before lstat: `link/` can otherwise resolve to a directory.
    let clean: PathBuf = path.components().collect();
    ensure!(
        clean.symlink_metadata()?.is_dir(),
        "expected a directory, not a link"
    );
    ensure!(
        !clean.ancestors().any(git_name),
        "path through a git directory"
    );
    let id = identity(&clean)?;
    let root = canonical(&clean)?;
    ensure!(
        identity(&root)? == id && clean.symlink_metadata()?.is_dir(),
        "directory changed while resolving path"
    );
    ensure!(root.to_str().is_some(), "non-UTF-8 directory path");
    Ok(root)
}

pub(crate) fn scan(store: &Store, dir: &Path) -> Result<Vec<Candidate>> {
    let mut found = Vec::new();
    let dir = directory(dir)?;
    let guards = Guards::load(store, &dir)?;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if path.to_str().is_some()
            && guards.check(store, &path).is_ok()
            && let Ok(proof) = inspect(&path, &path, false)
        {
            found.push(Candidate { path, proof });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

pub(crate) fn one(store: &Store, path: &Path, yes: bool, force: bool) -> Result<Candidate> {
    ensure!(path.file_name().is_some(), "expected a named directory");
    let path = directory(path)?;
    let parent = path.parent().context("cannot prune a filesystem root")?;
    let check = || Guards::load(store, parent)?.check(store, &path);
    check()?;
    let before = identity(&path)?;
    let proof = inspect(&path, &path, force)?;
    if yes {
        let _lock = store
            .try_lock_pod(&pod::pod_id(&path), "prune")?
            .context("pod is busy")?;
        check()?;
        ensure!(
            identity(&path)? == before,
            "directory replaced before removal"
        );
        ensure!(
            inspect(&path, &path, force)? == proof,
            "directory changed before removal"
        );
        let trash = files::trash_path(&path);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&trash)?;
        let moved = trash.join("tree");
        if let Err(e) = retry(&path, || fs::rename(&path, &moved)) {
            let _ = fs::remove_dir(&trash);
            return Err(e);
        }
        let finish = || -> Result<()> {
            ensure!(
                identity(&moved)? == before,
                "directory replaced during rename"
            );
            ensure!(!exists(&path)?, "original path in use again");
            check()?;
            ensure!(
                inspect(&moved, &path, force)? == proof,
                "directory changed during rename"
            );
            if proof == Proof::LinksOnly {
                remove_links(&moved, &trash.join("link"))?;
            } else {
                files::remove_trash(&moved)?;
            }
            retry(&trash, || fs::remove_dir(&trash))
        };
        finish().with_context(|| format!("removal incomplete; inspect {}", trash.display()))?;
    }
    Ok(Candidate { path, proof })
}

fn retry(path: &Path, op: impl FnMut() -> io::Result<()>) -> Result<()> {
    fsutil::retry(op).map_err(|e| inuse::error(path, e))
}

fn remove_links(tree: &Path, slot: &Path) -> Result<()> {
    // Close each ReadDir before descending. A deep tree must not cost one handle per level.
    let mut pending = vec![tree.to_owned()];
    let mut empty = Vec::new();
    while let Some(dir) = pending.pop() {
        ensure!(dir.symlink_metadata()?.is_dir(), "directory replaced");
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                pending.push(path);
            } else {
                ensure!(meta.is_symlink(), "unexpected file: {}", path.display());
                // A regular file substituted just before rename must survive, even on Unix
                // where unlink would otherwise happily delete it instead of the link.
                ensure!(!exists(slot)?, "link slot occupied");
                retry(&path, || fs::rename(&path, slot))?;
                retry(slot, || unlink(slot))?;
            }
        }
        empty.push(dir);
    }
    for dir in empty.into_iter().rev() {
        retry(&dir, || fs::remove_dir(&dir))?;
    }
    Ok(())
}

fn unlink(slot: &Path) -> io::Result<()> {
    let meta = slot.symlink_metadata()?;
    if !meta.is_symlink() {
        return Err(io::Error::other("link replaced by a file"));
    }
    files::remove_link(slot, &meta)
}

// Device numbers cannot distinguish a bind mount of another directory on the same volume.
#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut info = std::mem::MaybeUninit::<libc::statx>::uninit();
    // SAFETY: name is NUL terminated, statx writes the output buffer on success.
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            info.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("cannot check mount at {}", path.display()));
    }
    // SAFETY: statx succeeded; check the returned mask before using the requested field.
    let info = unsafe { info.assume_init() };
    ensure!(
        info.stx_mask & libc::STATX_MNT_ID != 0,
        "kernel did not report a mount ID"
    );
    Ok(info.stx_mnt_id)
}

#[cfg(target_os = "macos")]
fn mount_id(path: &Path) -> Result<Vec<libc::c_char>> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: name is NUL terminated, statfs writes the output buffer on success.
    if unsafe { libc::statfs(name.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("cannot check mount at {}", path.display()));
    }
    // SAFETY: statfs succeeded. Compare mount paths, not the underlying devices.
    let mount = unsafe { info.assume_init() }.f_mntonname;
    let end = mount
        .iter()
        .position(|&b| b == 0)
        .context("truncated mount path")?;
    ensure!(
        end > 0 && end + 1 < mount.len(),
        "unknown or truncated mount path"
    );
    Ok(mount[..end].to_vec())
}

#[cfg(windows)]
fn mount_id(_: &Path) -> Result<()> {
    // Windows directory mount points are reparse points, handled as links, not directories.
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn mount_id(_: &Path) -> Result<()> {
    anyhow::bail!("cannot verify mount boundaries on this platform")
}

#[cfg(unix)]
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata()?;
    Ok((m.dev(), m.ino()))
}

#[cfg(windows)]
fn identity(path: &Path) -> io::Result<(u32, u32, u32)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_boundaries_stop_inspection_before_descent_even_in_trash() {
        let t = tempfile::tempdir().unwrap();
        let original = t.path().join("old");
        for tree in [&original, &t.path().join("trash")] {
            let nested = tree.join("nested");
            let volume = nested.join("volume");
            fs::create_dir_all(volume.join(".git")).unwrap();
            for boundary in [tree, &volume] {
                // Everything is on the same real device; only the synthetic mount ID differs.
                let err = inspect_with(tree, &original, true, |path| {
                    assert!(!path.starts_with(boundary) || path == boundary);
                    Ok(if path == boundary { 2 } else { 1 })
                })
                .unwrap_err();
                assert!(err.to_string().contains("cross a mount"), "{err}");
                assert!(volume.join(".git").is_dir());
            }
        }
    }

    #[test]
    fn files_appearing_after_inspection_or_in_place_of_a_link_survive() {
        let t = tempfile::tempdir().unwrap();
        let tree = t.path().join("tree");
        let target = t.path().join("target");
        fs::create_dir(&tree).unwrap();
        fs::create_dir(&target).unwrap();
        let link = tree.join("dep");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        junction::create(&target, &link).unwrap();
        assert_eq!(inspect(&tree, &tree, true).unwrap(), Proof::LinksOnly);
        let late = tree.join("late");
        fs::write(&late, "keep").unwrap();
        let slot = t.path().join("link");
        assert!(remove_links(&tree, &slot).is_err());
        assert_eq!(fs::read(&late).unwrap(), b"keep");
        fs::rename(&late, &slot).unwrap();
        assert!(unlink(&slot).is_err());
        assert_eq!(fs::read(&slot).unwrap(), b"keep");
    }
}
