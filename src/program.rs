//! Programs named without their extension, `npx` for `npx.cmd`.
//!
//! Only Windows has such names. There std finds `npx.exe` for `npx`, but no script, so the same
//! config would not work everywhere: node tools are installed as `.cmd` scripts. An `.exe` is left
//! to std, so a script is only looked for where there is none.
//!
//! [`on_path`] is for plugins, where no config says which program is meant but its name.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::PathBuf;
#[cfg(any(windows, test))]
use std::{fs, path::Path};

use anyhow::{Result, bail};

use crate::worktree;

/// What `PATHEXT` may name and `CreateProcess` runs (a script through `cmd`, which std starts for
/// it). `.exe` is not here: std looks for it.
#[cfg(any(windows, test))]
const EXTENSIONS: [&str; 3] = ["com", "bat", "cmd"];

/// `program` with the extension it has on disk if it is a script named without one, otherwise as
/// it is. A bare name is searched for in the directories that std searches; `env` is what is added
/// to the environment of the process, where `PATH` may be another one.
#[cfg(windows)]
pub(crate) fn complete(program: PathBuf, env: &BTreeMap<String, String>) -> PathBuf {
    let dirs = search_dirs(env);
    let pathext = std::env::var("PATHEXT").unwrap_or_default();
    find(&program, &dirs, &extensions(&pathext, &EXTENSIONS)).unwrap_or(program)
}

#[cfg(not(windows))]
pub(crate) fn complete(program: PathBuf, _env: &BTreeMap<String, String>) -> PathBuf {
    program
}

/// The directories where std's `Command` looks for a bare name, in its order.
#[cfg(windows)]
fn search_dirs(env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    use std::env::{current_exe, split_paths, var_os};

    let mut dirs = Vec::new();
    // The last one wins, as in the environment of the process.
    let path = env
        .iter()
        .rfind(|(key, _)| key.eq_ignore_ascii_case("PATH"));
    if let Some((_, path)) = path {
        dirs.extend(split_paths(path));
    }
    if let Ok(exe) = current_exe() {
        dirs.extend(exe.parent().map(Path::to_path_buf));
    }
    if let Some(windows) = var_os("SystemRoot").map(PathBuf::from) {
        dirs.push(windows.join("System32"));
        dirs.push(windows);
    }
    if let Some(path) = var_os("PATH") {
        dirs.extend(split_paths(&path));
    }
    dirs.retain(|dir| !dir.as_os_str().is_empty());
    dirs
}

/// Those `of` which `PATHEXT` names, in its order. It may name others (`.JS`).
#[cfg(any(windows, test))]
fn extensions(pathext: &str, of: &[&'static str]) -> Vec<&'static str> {
    let pathext = if pathext.is_empty() {
        ".COM;.EXE;.BAT;.CMD"
    } else {
        pathext
    };
    pathext
        .split(';')
        .filter_map(|known| {
            let known = known.trim().strip_prefix('.')?;
            of.iter()
                .copied()
                .find(|ext| known.eq_ignore_ascii_case(ext))
        })
        .collect()
}

/// The file for `name` in the first directory of `path` that has an executable one, with an extension of
/// `PATHEXT` on Windows. Directories that are not absolute do not count, as they depend on where `bp` is
/// called from, nor do those `inside` which nobody installs programs: a worktree may bring its own.
pub(crate) fn on_path(name: &str, path: &OsStr, inside: &[PathBuf]) -> Result<PathBuf> {
    #[cfg(windows)]
    let names: Vec<String> = {
        let pathext = std::env::var("PATHEXT").unwrap_or_default();
        let extensions = extensions(&pathext, &["com", "exe", "bat", "cmd"]);
        let with = |ext: &&str| format!("{name}.{ext}");
        extensions.iter().map(with).collect()
    };
    #[cfg(not(windows))]
    let names = [name.to_owned()];

    let mut skipped = None;
    for dir in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
        for file in names.iter().map(|name| dir.join(name)) {
            if !file.is_file() {
                continue;
            }
            // It may be a link.
            let real = worktree::canonical(&dir).unwrap_or_else(|_| dir.clone());
            let why = if inside.iter().any(|root| real.starts_with(root)) {
                "belongs to a worktree or main checkout that this command is about or runs in"
            } else if !is_executable(&file) {
                "is not executable"
            } else {
                return Ok(file);
            };
            skipped.get_or_insert_with(|| format!("{} {why}", file.display()));
        }
    }
    match skipped {
        Some(skipped) => bail!("{skipped}"),
        None => bail!("there is no {name} on PATH"),
    }
}

#[cfg(unix)]
fn is_executable(file: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    // Asks for this user, as the shell does: the permission may be for others only.
    std::ffi::CString::new(file.as_os_str().as_bytes())
        // SAFETY: plain system call with a string that ends with NUL.
        .is_ok_and(|file| unsafe { libc::access(file.as_ptr(), libc::X_OK) } == 0)
}

/// Its extension tells.
#[cfg(windows)]
fn is_executable(_file: &Path) -> bool {
    true
}

/// The script that `program` names without its extension, if std would find no `.exe` for it. A
/// file without an extension does not count: next to a script it is the `sh` script of npm. At a
/// path std would run it if it were an executable, so that one gives way to a script beside it.
#[cfg(any(windows, test))]
fn find(program: &Path, dirs: &[PathBuf], extensions: &[&str]) -> Option<PathBuf> {
    let name = program.file_name()?.to_str()?;
    if name.contains('.') {
        return None;
    }
    let own_dir;
    let dirs = if program.is_absolute() {
        own_dir = [program.parent()?.to_path_buf()];
        &own_dir
    } else if program.as_os_str() == name {
        dirs
    } else {
        return None;
    };
    // Not `exists`, as in std: it would follow the link that an app from the Store is.
    let exe = format!("{name}.exe");
    if dirs
        .iter()
        .any(|dir| fs::symlink_metadata(dir.join(&exe)).is_ok())
    {
        return None;
    }
    dirs.iter()
        // A relative one would be the current directory or depend on it, and `cmd` would look for
        // the script from another one.
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            extensions
                .iter()
                .map(move |ext| dir.join(format!("{name}.{ext}")))
        })
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dirs {
        tmp: tempfile::TempDir,
        dirs: Vec<PathBuf>,
    }

    /// Directories with empty files, in the order of the search.
    fn dirs(files: &[&[&str]]) -> Dirs {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = files
            .iter()
            .enumerate()
            .map(|(i, files)| {
                let dir = tmp.path().join(i.to_string());
                fs::create_dir(&dir).unwrap();
                for file in *files {
                    fs::write(dir.join(file), "").unwrap();
                }
                dir
            })
            .collect();
        Dirs { tmp, dirs }
    }

    impl Dirs {
        /// Where `program` is found, relative to the parent of the directories.
        fn find(&self, program: &str) -> Option<PathBuf> {
            let found = find(Path::new(program), &self.dirs, &extensions("", &EXTENSIONS))?;
            Some(found.strip_prefix(self.tmp.path()).unwrap().to_path_buf())
        }
    }

    fn found(dir: &str, file: &str) -> Option<PathBuf> {
        Some(Path::new(dir).join(file))
    }

    #[test]
    fn pathext_gives_the_order_and_only_what_runs() {
        assert_eq!(extensions("", &EXTENSIONS), ["com", "bat", "cmd"]);
        assert_eq!(
            extensions(".CMD; .Com;.EXE;.VBS;.JS;;bat;.bat", &EXTENSIONS),
            ["cmd", "com", "bat"]
        );
        assert!(extensions(".EXE", &EXTENSIONS).is_empty());
        assert_eq!(extensions(".CMD;.EXE;.JS", &["exe", "cmd"]), ["cmd", "exe"]);

        let d = dirs(&[&["x.js", "x.bat", "x.cmd"]]);
        for (pathext, file) in [(".JS;.BAT;.CMD", "x.bat"), (".JS;.CMD;.BAT", "x.cmd")] {
            let path = find(Path::new("x"), &d.dirs, &extensions(pathext, &EXTENSIONS));
            assert_eq!(path, Some(d.dirs[0].join(file)));
        }
    }

    fn join(dirs: &[&Path]) -> std::ffi::OsString {
        std::env::join_paths(dirs).unwrap()
    }

    /// Of the kind that [`on_path`] finds here.
    fn program(dir: &Path) -> PathBuf {
        let file = dir.join(if cfg!(windows) { "bp-x.cmd" } else { "bp-x" });
        fs::write(&file, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        file
    }

    #[test]
    fn a_plugin_is_the_first_program_that_is_not_the_worktrees_own() {
        let d = dirs(&[&[], &["bp-x", "bp-x.txt"], &[], &[]]);
        let [empty, unusable, first, second] = &d.dirs[..] else {
            panic!()
        };
        let find = |dirs: &[&Path], inside: &[PathBuf]| on_path("bp-x", &join(dirs), inside);
        let error = find(&[empty], &[]).unwrap_err().to_string();
        assert!(error.contains("no bp-x on PATH"), "{error}");
        let (one, two) = (program(first), program(second));
        assert_eq!(find(&[empty, unusable, first, second], &[]).unwrap(), one);
        #[cfg(unix)]
        {
            let error = find(&[unusable], &[]).unwrap_err().to_string();
            assert!(error.contains("is not executable"), "{error}");

            // Ours, but executable for others only. Root may run it all the same.
            use std::os::unix::fs::PermissionsExt;
            let not_for_us = unusable.join("bp-x");
            fs::set_permissions(&not_for_us, fs::Permissions::from_mode(0o611)).unwrap();
            // SAFETY: plain system call.
            if unsafe { libc::geteuid() } != 0 {
                assert_eq!(find(&[unusable, second], &[]).unwrap(), two);
            }
        }

        let root = worktree::canonical(first).unwrap();
        let bin = first.join("node_modules");
        fs::create_dir(&bin).unwrap();
        program(&bin);
        let inside = [root];
        assert_eq!(find(&[&bin, first, second], &inside).unwrap(), two);
        let error = find(&[&bin], &inside).unwrap_err().to_string();
        assert!(error.contains("belongs to a worktree"), "{error}");
        #[cfg(unix)]
        {
            let link = d.tmp.path().join("link");
            std::os::unix::fs::symlink(&bin, &link).unwrap();
            assert_eq!(find(&[&link, second], &inside).unwrap(), two);
        }
    }

    #[cfg(unix)] // Windows may have the temporary directory on another drive.
    #[test]
    fn plugins_are_not_searched_for_in_relative_directories() {
        let d = dirs(&[&[], &[]]);
        program(&d.dirs[0]);
        let up = std::env::current_dir().unwrap();
        let up: PathBuf = up.components().skip(1).map(|_| "..").collect();
        let relative = up.join(d.dirs[0].strip_prefix("/").unwrap());
        assert!(relative.join("bp-x").is_file());
        assert!(on_path("bp-x", &join(&[Path::new(""), &relative]), &[]).is_err());
        let two = program(&d.dirs[1]);
        let path = join(&[&relative, &d.dirs[1]]);
        assert_eq!(on_path("bp-x", &path, &[]).unwrap(), two);
    }

    #[test]
    fn a_bare_name_is_the_first_script_in_the_directories() {
        let d = dirs(&[
            &["npx", "npx.ps1", "vite"],
            &["npx", "npx.cmd"],
            &["npx.bat", "npx.com"],
        ]);
        assert_eq!(d.find("npx"), found("1", "npx.cmd"));
        assert_eq!(d.find("vite"), None);
        assert_eq!(d.find("nothing"), None);

        fs::create_dir(d.dirs[0].join("npx.cmd")).unwrap();
        assert_eq!(d.find("npx"), found("1", "npx.cmd"));
    }

    #[test]
    fn what_std_finds_is_left_to_it() {
        // Wherever it is: it was found before scripts were.
        let d = dirs(&[&["x.com", "x.cmd", "y.cmd"], &["x.exe", "y.cmd.exe"]]);
        assert_eq!(d.find("x"), None);
        assert_eq!(d.find("y"), found("0", "y.cmd"));
        // With an extension, or what looks like one.
        assert_eq!(d.find("y.cmd"), None);
        let d = dirs(&[&["a.b.cmd"]]);
        assert_eq!(d.find("a.b"), None);
    }

    #[test]
    fn a_path_is_completed_where_it_is() {
        let d = dirs(&[&["vite", "vite.cmd", "both.cmd", "both.exe"], &["else.cmd"]]);
        let find = |program: &Path| find(program, &d.dirs, &extensions("", &EXTENSIONS));
        let vite = d.dirs[0].join("vite");
        assert_eq!(find(&vite), Some(d.dirs[0].join("vite.cmd")));
        assert_eq!(find(&d.dirs[0].join("both")), None);
        assert_eq!(find(&d.dirs[0].join("else")), None);
        // Relative to a directory that is not known here.
        assert_eq!(find(&Path::new("0").join("vite")), None);
        assert_eq!(find(Path::new("./vite")), None);
        assert_eq!(find(Path::new("vite/")), None);
        assert_eq!(find(Path::new("..")), None);
    }

    /// An app from the Store is a link that cannot be followed.
    #[cfg(unix)]
    #[test]
    fn an_exe_that_is_a_link_is_left_to_std() {
        let d = dirs(&[&["x.cmd"], &[]]);
        std::os::unix::fs::symlink("gone", d.dirs[1].join("x.exe")).unwrap();
        assert_eq!(d.find("x"), None);
    }

    #[cfg(unix)] // Windows may have the temporary directory on another drive.
    #[test]
    fn scripts_are_not_searched_for_in_relative_directories() {
        let mut d = dirs(&[&["x.cmd"], &["x.cmd"]]);
        let up: PathBuf = std::env::current_dir()
            .unwrap()
            .components()
            .skip(1)
            .map(|_| "..")
            .collect();
        d.dirs[0] = up.join(d.dirs[0].strip_prefix("/").unwrap());
        assert!(d.dirs[0].join("x.cmd").is_file());
        assert_eq!(d.find("x"), found("1", "x.cmd"));
    }

    #[cfg(windows)]
    #[test]
    fn directories_are_searched_in_the_order_of_std() {
        let env = |key: &str| BTreeMap::from([(key.to_owned(), r#"C:\a;;"C:\b;c""#.to_owned())]);
        let without = search_dirs(&BTreeMap::new());
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        assert_eq!(
            without[0],
            std::env::current_exe().unwrap().parent().unwrap()
        );
        assert_eq!(without[1], system);
        for key in ["PATH", "Path"] {
            let with = search_dirs(&env(key));
            assert_eq!(with[..2], [r"C:\a", r"C:\b;c"].map(PathBuf::from));
            assert_eq!(with[2..], without);
        }
    }
}
