//! Ignored paths the worktree's file rules leave unaccounted for.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::{config, fsutil::identity, worktree};

/// Both discovery and status must use the requested checkout, not a hook's repository or index.
pub(crate) fn git() -> Command {
    let mut git = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        git.env_remove(key);
    }
    git
}

pub(crate) fn uncovered(main: &Path, files: &[config::FileSpec]) -> Result<Vec<String>> {
    let sources: Vec<_> = files
        .iter()
        .map(|f| config::normalize(f.source()))
        .collect();
    // `matching` collapses ignored directories but not a non-ignored parent of ignored files.
    // Without renames every NUL-delimited record has a status, never a second bare path.
    let output = worktree::git_output(
        git(),
        main,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=normal",
            "--no-renames",
            "--ignore-submodules=all",
        ],
    )?;
    // Git can skip unreadable directories with exit 0. Diagnostics are localized, not structured.
    ensure!(
        output.stderr.is_empty(),
        "git status may be incomplete: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let status = String::from_utf8(output.stdout).context("git printed non-UTF-8 output")?;
    let sources: Vec<_> = sources.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for path in status.split('\0').filter_map(|s| s.strip_prefix("!! ")) {
        let name = path.trim_end_matches('/');
        // A junction can look like a directory to Git for Windows. Never list its target.
        #[cfg(windows)]
        if !real_dirs(main, Path::new(name).parent().unwrap())? {
            continue;
        }
        let dir = path.ends_with('/')
            && fs::symlink_metadata(main.join(name))
                .with_context(|| format!("cannot inspect {name:?}"))?
                .is_dir();
        visit(main, "", name, dir, &sources, &mut out)?;
    }
    out.sort_unstable();
    Ok(out)
}

fn real_dirs(main: &Path, relative: &Path) -> Result<bool> {
    if !main.symlink_metadata()?.is_dir() {
        return Ok(false);
    }
    let mut path = main.to_owned();
    for part in relative {
        path.push(part);
        if !path
            .symlink_metadata()
            .with_context(|| format!("cannot inspect {path:?}"))?
            .is_dir()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

// Check before and after the listing, before using any child names. Not an atomic snapshot:
// a substitution undone between checks can escape detection.
fn checked_read<T>(
    main: &Path,
    relative: &Path,
    read: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let path = main.join(relative);
    ensure!(
        real_dirs(main, relative)?,
        "directory changed: {relative:?}"
    );
    let before = identity(&path)?;
    let result = read(&path).with_context(|| format!("cannot read {relative:?}"))?;
    ensure!(
        real_dirs(main, relative)? && identity(&path)? == before,
        "directory changed: {relative:?}"
    );
    Ok(result)
}

// Only ask the filesystem about a potential case alias. Two names can even be hard links to
// the same file: if the rule spelling occurs literally in the listing, it names another entry.
fn same_name(main: &Path, parent: &Path, actual: &str, rule: &str) -> Result<bool> {
    if actual == rule {
        return Ok(true);
    }
    if !actual.eq_ignore_ascii_case(rule)
        && ((actual.is_ascii() && rule.is_ascii()) || actual.to_uppercase() != rule.to_uppercase())
    {
        return Ok(false);
    }
    checked_read(main, parent, |dir| {
        let id = match identity(&dir.join(rule)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        if id != identity(&dir.join(actual))? {
            return Ok(false);
        }
        for entry in fs::read_dir(dir)? {
            if entry?.file_name() == rule {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

fn visit(
    main: &Path,
    prefix: &str,
    relative: &str,
    dir: bool,
    sources: &[&str],
    out: &mut Vec<String>,
) -> Result<()> {
    // Pass down only unmatched suffixes. A case alias high up in a large ignored tree
    // must not cause another lookup of the parent for every child.
    let name = format!("{prefix}{relative}");
    let mut below = Vec::new();
    'rules: for &source in sources {
        let mut rule = source;
        let mut offset = prefix.len();
        for part in relative.split('/') {
            let (expected, rest) = rule.split_once('/').unwrap_or((rule, ""));
            let parent = Path::new(name[..offset].trim_end_matches('/'));
            if !same_name(main, parent, part, expected)? {
                continue 'rules;
            }
            if rest.is_empty() {
                return Ok(());
            }
            rule = rest;
            offset += part.len() + 1;
        }
        below.push(rule);
    }
    if !dir {
        out.push(name);
        return Ok(());
    }
    let prefix = format!("{name}/");
    if below.is_empty() {
        out.push(prefix);
        return Ok(());
    }
    // Only expand a directory Git reported as ignored in its entirety. Git already splits
    // trees with tracked entries. Follow only branches leading to a rule, never links.
    let children = checked_read(main, Path::new(&name), |path| {
        fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), entry.file_type()?.is_dir()))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    for (child, dir) in children {
        let child = child
            .to_str()
            .with_context(|| format!("non-UTF-8 name in {name:?}"))?;
        visit(main, &prefix, child, dir, &below, out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_rejects_a_replaced_parent_even_if_the_child_identity_is_unchanged() {
        let t = tempfile::tempdir().unwrap();
        let main = t.path().join("main");
        let parent = main.join("cache");
        let moved = t.path().join("moved");
        fs::create_dir_all(parent.join("nested")).unwrap();
        let result = checked_read(&main, Path::new("cache/nested"), |_| {
            fs::rename(&parent, &moved)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&moved, &parent)?;
            #[cfg(windows)]
            junction::create(&moved, &parent)?;
            Ok(())
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("directory changed")
        );
    }

    #[test]
    fn listing_rejects_a_replacement_directory() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join("cache")).unwrap();
        let result = checked_read(t.path(), Path::new("cache"), |path| {
            fs::rename(path, t.path().join("old"))?;
            fs::create_dir(path)?;
            Ok(())
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("directory changed")
        );
    }
}
