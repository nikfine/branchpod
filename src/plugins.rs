//! Plugins: programs `bp-<name>` on `PATH` that are told what `up`, `down` and `gc` did to a pod.
//!
//! The command itself runs them, at its very end: the pod lock is released, the result is printed, and
//! nothing that a plugin does can change it any more. So a plugin may call `bp` for the same pod. Each is
//! started once and gets all events on stdin, a document per line, as `bp events` has them. All run at the
//! same time, each with a limit, so several do not take longer than one.
//!
//! Only plugins that the config of the user names are run, never whatever `PATH` has. Without one nothing
//! here looks at the pod or at `PATH`.
//!
//! What is left of a plugin's process tree is killed when the plugin exits, its time is up or we are told
//! to end.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::pod::Store;
use crate::{cli, commands, console, diagnostics, events, proc, program, readiness, worktree};

/// The plugins that a `bp` runs under, separated by commas. None of them is told what it does itself:
/// one that calls `bp` would be started again and again.
pub(crate) const CHAIN: &str = "BRANCHPOD_PLUGIN";

const POLL: Duration = Duration::from_millis(20);

/// For all plugins together, after the last of them has exited or run out of time: until their processes
/// are gone and their stderr is read. What has left the process tree may hold that open for ever.
const CLEANUP: Duration = Duration::from_secs(2);

/// What plugins are to be told once the command is done.
#[derive(Default)]
pub(crate) struct Outbox {
    home: PathBuf,
    mail: BTreeMap<String, Mail>,
}

#[derive(Default)]
struct Mail {
    timeout: Duration,
    lines: String,
    /// Of the pods it is about, and the one we are called from. No plugin comes from there.
    checkouts: Vec<PathBuf>,
}

impl Outbox {
    /// Does `work` on pod `id`, whose lock the caller holds, and keeps what that changed for `plugins`
    /// (names with time limits in seconds).
    pub(crate) fn observe<T>(
        &mut self,
        store: &Store,
        id: &str,
        plugins: &BTreeMap<String, u64>,
        by_gc: bool,
        work: impl FnOnce() -> T,
    ) -> T {
        if plugins.is_empty() {
            return work();
        }
        let before = events::Held::look(store, id);
        let result = work();
        match before.and_then(|before| before.told(store, id, by_gc)) {
            Ok(told) if told.lines.is_empty() => {}
            Ok(told) => {
                store.home().clone_into(&mut self.home);
                for (name, &seconds) in plugins {
                    let mail = self.mail.entry(name.clone()).or_default();
                    mail.timeout = mail.timeout.max(Duration::from_secs(seconds));
                    for line in &told.lines {
                        mail.lines.push_str(line);
                        mail.lines.push('\n');
                    }
                    mail.checkouts.extend_from_slice(&told.checkouts);
                }
            }
            Err(e) => cli::notice(format_args!(
                "warning: plugins are not told about pod {id}: {e:#}"
            )),
        }
        result
    }

    /// Runs the plugins and waits for them. The caller holds no lock and has printed its result.
    pub(crate) fn deliver(mut self) {
        if self.mail.is_empty() {
            return;
        }
        // The caller may have ignored SIGCHLD, and the exit statuses would be lost.
        let _ = proc::collect_exits();
        // `npm run` in one worktree may bring up or clean another one.
        if let Ok(here) = worktree::Worktree::resolve_with_git(None, worktree::git()) {
            for mail in self.mail.values_mut() {
                mail.checkouts.push(here.root.clone());
                mail.checkouts.extend(here.main_checkout.clone());
            }
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let chain = std::env::var(CHAIN).unwrap_or_default();
        self.deliver_with(&path, &chain, |name, problem| {
            // For who does not see our stderr. What the plugin printed is in the run log already.
            let short = problem.lines().next().unwrap_or_default();
            tracing::warn!(plugin = name, problem = short);
            cli::notice(format_args!("warning: plugin {name} {problem}"));
        });
    }

    fn deliver_with(self, path: &OsStr, chain: &str, mut failed: impl FnMut(&str, &str)) {
        let mut found = Vec::new();
        for (name, mail) in self.mail {
            if chain.split(',').any(|above| above == name) {
                continue;
            }
            match program::on_path(&format!("bp-{name}"), path, &mail.checkouts) {
                Ok(file) => found.push((name, file, mail)),
                Err(e) => failed(&name, &format!("was not run: {e:#}")),
            }
        }
        // Not before: a directory of PATH that hangs must not keep us from being interrupted.
        let signals = console::HeldSignals::hold();
        let mut running = Vec::new();
        for (name, file, mail) in found {
            if signals.caught() {
                break;
            }
            match Plugin::start(&name, &file, mail, &self.home, chain) {
                Ok(plugin) => running.push(plugin),
                Err(e) => failed(&name, &format!("was not run: {e:#}")),
            }
        }
        while !signals.caught() {
            // Each time all of them: what one has left running must not wait for the others.
            let still = running.iter_mut().map(|p| !p.is_over());
            if still.filter(|&still| still).count() == 0 {
                break;
            }
            thread::sleep(POLL);
        }
        if signals.caught() {
            running.iter_mut().for_each(Plugin::abandon);
        }
        // This ends us if one was caught. From here on nothing of a plugin runs.
        signals.release();
        let until = Instant::now() + CLEANUP;
        for plugin in running {
            let name = plugin.name.clone();
            if let Some(problem) = plugin.finish(until) {
                failed(&name, &problem);
            }
        }
    }
}

struct Plugin {
    name: String,
    tree: proc::Tree,
    timeout: Duration,
    deadline: Instant,
    /// Set once it has exited or its time is up, and its processes were told to end.
    over: Option<Over>,
    stderr: diagnostics::StderrTail,
    span: tracing::Span,
}

struct Over {
    timed_out: bool,
    killed: io::Result<()>,
}

impl Plugin {
    fn start(name: &str, file: &Path, mail: Mail, home: &Path, chain: &str) -> Result<Plugin> {
        // Before the start, so that nothing can fail after it. A plugin that does not read must not
        // block us, and one that does not want to read is fine.
        let (stdin, mut writer) = io::pipe()?;
        thread::Builder::new().spawn(move || {
            let _ = writer.write_all(mail.lines.as_bytes());
        })?;
        let (stderr, tail) = diagnostics::stderr_pipe()?;

        let mut chain = chain.to_owned();
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(name);
        let mut cmd = Command::new(file);
        worktree::clear_git_env(&mut cmd);
        cmd.env(crate::pod::HOME_ENV, home)
            .env(CHAIN, chain)
            // Not the worktree, which could then not be removed on Windows, and may be gone.
            .current_dir(home)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(stderr);
        let span = diagnostics::command("plugin", &cmd).exit();
        let tree =
            proc::Tree::spawn(cmd).with_context(|| format!("cannot run {}", file.display()))?;
        Ok(Plugin {
            name: name.to_owned(),
            tree,
            timeout: mail.timeout,
            deadline: Instant::now() + mail.timeout,
            over: None,
            stderr: tail,
            span,
        })
    }

    /// Whether it has exited or run out of time. Then the rest of its processes are killed at once.
    fn is_over(&mut self) -> bool {
        if self.over.is_none() {
            let timed_out = match self.tree.exited() {
                Ok(true) => false,
                Ok(false) if Instant::now() < self.deadline => return false,
                _ => true,
            };
            self.over = Some(Over {
                timed_out,
                killed: self.tree.terminate(),
            });
        }
        true
    }

    /// We are to end, and it must not outlive us.
    fn abandon(&mut self) {
        if self.over.is_none() {
            let _ = self.tree.terminate();
        }
    }

    /// What went wrong, if anything did.
    fn finish(mut self, until: Instant) -> Option<String> {
        let status = readiness::reap(&mut self.tree, until);
        let mut over = self.over?;
        if over.killed.is_err() && self.tree.gone_by(until) {
            over.killed = Ok(());
        }
        let left = until.saturating_duration_since(Instant::now());
        let stderr = self.stderr.wait(left);
        let stderr = String::from_utf8_lossy(&stderr);
        self.span.record("stderr", stderr.as_ref());
        if let Ok(status) = &status {
            self.span.record("status", tracing::field::display(status));
        }
        let problem = match (over.killed, status) {
            (Err(e), _) | (_, Err(e)) => format!("cannot be stopped: {e}"),
            _ if over.timed_out => format!("was stopped after {} s", self.timeout.as_secs()),
            (_, Ok(status)) if status.success() => return None,
            (_, Ok(status)) => format!("failed ({status})"),
        };
        Some(problem + &commands::stderr_tail(&stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin from a script for each shell.
    fn plugin(dir: &Path, name: &str, windows: &str, unix: &str) {
        let (file, text) = if cfg!(windows) {
            (
                format!("bp-{name}.cmd"),
                format!("@echo off\r\n{windows}\r\n"),
            )
        } else {
            (format!("bp-{name}"), format!("#!/bin/sh\n{unix}\n"))
        };
        let file = dir.join(file);
        std::fs::write(&file, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&file, mode).unwrap();
        }
    }

    /// Runs the plugins in `dir`, each with `lines`; what is reported, and how long it took.
    fn deliver(dir: &Path, names: &[&str], seconds: u64, lines: &str) -> (Vec<String>, Duration) {
        let mail = |name: &&str| {
            let mail = Mail {
                timeout: Duration::from_secs(seconds),
                lines: lines.to_owned(),
                checkouts: Vec::new(),
            };
            ((*name).to_owned(), mail)
        };
        let outbox = Outbox {
            home: dir.to_path_buf(),
            mail: names.iter().map(mail).collect(),
        };
        let mut failures = Vec::new();
        let started = Instant::now();
        outbox.deliver_with(dir.as_os_str(), "above", |name, problem| {
            failures.push(format!("{name}: {problem}"));
        });
        (failures, started.elapsed())
    }

    /// More than any pipe holds.
    fn long() -> String {
        "{\"a\":\"line\"}\n".repeat(200_000)
    }

    #[test]
    fn who_does_not_read_blocks_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        plugin(dir, "ignores", "exit /b 0", "exit 0");
        plugin(dir, "sleeps", "ping -n 60 127.0.0.1 > nul", "sleep 60");
        let (failures, _) = deliver(dir, &["ignores"], 60, &long());
        assert_eq!(failures, Vec::<String>::new());
        let (failures, took) = deliver(dir, &["sleeps"], 1, &long());
        assert_eq!(failures, ["sleeps: was stopped after 1 s"]);
        assert!(took < Duration::from_secs(20), "{took:?}");
    }

    /// Out of reach for us, and it holds all that it has inherited.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_daemon_in_a_session_of_its_own_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let daemon = |end| format!("setsid sleep 12 & sleep 0.3; {end}");
        plugin(dir, "daemon", "", &daemon("exit 0"));
        plugin(dir, "fails", "", &daemon("echo the reason >&2; exit 1"));
        let (failures, took) = deliver(dir, &["daemon", "fails"], 60, &long());
        // What was said by then is not lost.
        assert_eq!(
            failures,
            ["fails: failed (exit status: 1); stderr:\n  the reason"]
        );
        assert!(took < Duration::from_secs(8), "{took:?}");
    }

    /// As with many shell scripts. On macOS their group cannot be signalled until the system has reaped
    /// what is left of them.
    #[cfg(unix)]
    #[test]
    fn a_plugin_may_leave_children_that_have_exited() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let names = ["a", "b", "c", "d", "e"];
        for name in names {
            plugin(dir, name, "", "(exit 0) & (exit 0) & exec sleep 0.3");
        }
        let (failures, _) = deliver(dir, &names, 60, "x\n");
        assert_eq!(failures, Vec::<String>::new());
    }

    #[test]
    fn all_of_a_long_text_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        plugin(dir, "reads", "findstr \"^\" > got", "cat > got");
        let (failures, _) = deliver(dir, &["reads"], 60, &long());
        assert_eq!(failures, Vec::<String>::new());
        let got = std::fs::read_to_string(dir.join("got")).unwrap();
        assert_eq!(got.lines().count(), 200_000);
        assert!(got.lines().all(|line| line == "{\"a\":\"line\"}"));
    }

    #[test]
    fn a_plugin_is_not_told_what_it_does_itself() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for name in ["above", "other"] {
            plugin(
                dir,
                name,
                "echo %BRANCHPOD_PLUGIN%> \"chain-%~n0\"",
                "echo $BRANCHPOD_PLUGIN > \"chain-${0##*/}\"",
            );
        }
        let (failures, _) = deliver(dir, &["above", "other"], 60, "x\n");
        assert_eq!(failures, Vec::<String>::new());
        let chain = std::fs::read_to_string(dir.join("chain-bp-other")).unwrap();
        assert_eq!(chain.trim(), "above,other");
        assert!(!dir.join("chain-bp-above").exists());
    }
}
