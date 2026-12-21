//! Ignored paths the worktree's file rules leave unaccounted for.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use crate::{config, worktree};

pub(crate) fn uncovered(main: &Path, files: &[config::FileSpec]) -> Result<Vec<String>> {
    let sources: Vec<_> = files
        .iter()
        .map(|f| config::normalize(f.source()))
        .collect();
    // Ask about the main checkout even when invoked by a hook in a linked worktree.
    let mut git = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        git.env_remove(key);
    }
    // `matching` collapses ignored directories but not a non-ignored parent of ignored files.
    // Without renames every NUL-delimited record has a status, never a second bare path.
    let status = worktree::run_git(
        git,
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
    let mut out = Vec::new();
    for path in status.split('\0').filter_map(|s| s.strip_prefix("!! ")) {
        let name = path.trim_end_matches('/');
        // A junction can look like a directory to Git for Windows. Never list its target.
        #[cfg(windows)]
        if through_link(main, name)? {
            continue;
        }
        let dir = path.ends_with('/')
            && fs::symlink_metadata(main.join(name))
                .with_context(|| format!("cannot inspect {name:?}"))?
                .is_dir();
        visit(main, name, dir, &sources, &mut out)?;
    }
    out.sort_unstable();
    Ok(out)
}

#[cfg(windows)]
fn through_link(main: &Path, name: &str) -> Result<bool> {
    for (end, _) in name.match_indices('/') {
        let parent = &name[..end];
        if !fs::symlink_metadata(main.join(parent))
            .with_context(|| format!("cannot inspect {parent:?}"))?
            .is_dir()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn visit(
    main: &Path,
    name: &str,
    dir: bool,
    sources: &[String],
    out: &mut Vec<String>,
) -> Result<()> {
    if sources.iter().any(|s| {
        name == s
            || name
                .strip_prefix(s)
                .is_some_and(|rest| rest.starts_with('/'))
    }) {
        return Ok(());
    }
    if !dir {
        out.push(name.to_owned());
        return Ok(());
    }
    let prefix = format!("{name}/");
    if !sources.iter().any(|s| s.starts_with(&prefix)) {
        out.push(prefix);
        return Ok(());
    }
    // Only expand a directory Git reported as ignored in its entirety. Git already splits
    // trees with tracked entries. Follow only branches leading to a rule, never links.
    let entries = fs::read_dir(main.join(name)).with_context(|| format!("cannot read {name:?}"))?;
    for entry in entries {
        let entry = entry?;
        let child = entry.file_name();
        let child = child
            .to_str()
            .with_context(|| format!("non-UTF-8 name in {name:?}"))?;
        visit(
            main,
            &format!("{prefix}{child}"),
            entry.file_type()?.is_dir(),
            sources,
            out,
        )?;
    }
    Ok(())
}
