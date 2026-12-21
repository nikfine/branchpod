//! A one-shot barrier, not a service or a resource of the pod.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::ReadinessSpec;
use crate::vars::Vars;
use crate::{commands, proc};

#[derive(Debug)]
pub(crate) struct Plan {
    argv: Vec<String>,
    timeout: Duration,
}

pub(crate) fn plan(spec: &ReadinessSpec, vars: &Vars) -> Result<Plan> {
    let argv = spec
        .run
        .iter()
        .enumerate()
        .map(|(i, arg)| {
            vars.render_text(arg)
                .with_context(|| format!("readiness.run[{i}]"))
        })
        .collect::<Result<_>>()?;
    Ok(Plan {
        argv,
        timeout: Duration::from_secs(spec.timeout_seconds),
    })
}

const POLL: Duration = Duration::from_millis(20);
const CLEANUP: Duration = Duration::from_secs(2);

impl Plan {
    pub(crate) fn run(&self, cwd: &Path) -> Result<()> {
        self.run_with(cwd, |_| {})
    }

    pub(crate) fn run_with(&self, cwd: &Path, prepare: impl FnOnce(&mut Command)) -> Result<()> {
        self.execute(cwd, prepare).context("readiness")
    }

    fn execute(&self, cwd: &Path, prepare: impl FnOnce(&mut Command)) -> Result<()> {
        // Keep the leader's pid reserved until the group has been signalled, even if the
        // caller ignored SIGCHLD. Start draining before spawn so thread failure is harmless.
        proc::collect_exits()?;
        let (reader, writer) = io::pipe()?;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new().spawn(move || {
            let _ = tx.send(tail(reader));
        })?;
        let program = commands::resolve_program(&self.argv[0], cwd, &Default::default());
        let mut cmd = Command::new(program);
        cmd.args(&self.argv[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(writer);
        prepare(&mut cmd);
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .context("timeout_seconds too large")?;
        let mut tree = proc::Tree::spawn(cmd).context("cannot start hook")?;
        let result = self.poll(&mut tree, deadline);
        // Even a successful hook must not leave background work behind. A descendant can
        // hold stderr open after the leader exits; never wait indefinitely for EOF or reap.
        let until = Instant::now() + CLEANUP;
        let cleanup = finish(&mut tree, until);
        let stderr = rx
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        let detail = commands::stderr_tail(&String::from_utf8_lossy(&stderr));
        if let Err(e) = result {
            if let Err(stop) = cleanup {
                bail!("{e:#}; cleanup failed: {stop}{detail}");
            }
            bail!("{e:#}{detail}");
        }
        let status = cleanup.context("cleanup failed")?;
        if !status.success() {
            bail!("hook failed ({status}){detail}");
        }
        Ok(())
    }

    fn poll(&self, tree: &mut proc::Tree, deadline: Instant) -> Result<()> {
        loop {
            let exited = tree.exited()?;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("timed out after {}s", self.timeout.as_secs());
            }
            if exited {
                return Ok(());
            }
            thread::sleep(POLL.min(left));
        }
    }
}

fn finish(tree: &mut proc::Tree, until: Instant) -> io::Result<std::process::ExitStatus> {
    tree.terminate()?;
    loop {
        if let Some(status) = tree.child().try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= until {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "hook did not exit"));
        }
        thread::sleep(POLL);
    }
}

fn tail(mut reader: io::PipeReader) -> Vec<u8> {
    const LIMIT: usize = 8192;
    let mut buf = [0; LIMIT];
    let mut bytes = std::collections::VecDeque::with_capacity(LIMIT);
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                bytes.drain(..(bytes.len() + n).saturating_sub(LIMIT));
                bytes.extend(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    bytes.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn readiness_requires_an_argv_and_positive_timeout() {
        for fields in [
            "run = ['x']",
            "run = []\ntimeout_seconds = 1",
            "run = ['x']\ntimeout_seconds = 0",
            "run = ['x']\ntimeout_seconds = -1",
        ] {
            assert!(Config::parse(&format!("version = 1\n[readiness]\n{fields}")).is_err());
        }
    }

    #[test]
    fn planning_and_spawn_errors_do_not_quote_arguments() {
        let config = Config::parse(
            "version = 1\n[readiness]\nrun = ['./missing-hook', 'private-{{command.app.stdout}}']\ntimeout_seconds = 5",
        ).unwrap();
        let spec = config.readiness.unwrap();
        let mut vars = Vars::new();
        let error = plan(&spec, &vars).unwrap_err();
        assert!(!format!("{error:#}").contains("private-"));
        vars.set("command.app.stdout", "value");
        let hook = plan(&spec, &vars).unwrap();
        assert_eq!(hook.argv[1], "private-value");
        let dir = tempfile::tempdir().unwrap();
        let error = hook.run(dir.path()).unwrap_err();
        assert!(!format!("{error:#}").contains("private-"));
    }

    #[test]
    fn an_exit_observed_after_the_deadline_is_not_success() {
        let hook = Plan {
            argv: vec!["git".into(), "--version".into()],
            timeout: Duration::from_secs(1),
        };
        let mut cmd = Command::new(&hook.argv[0]);
        cmd.args(&hook.argv[1..]).stdout(Stdio::null());
        let mut tree = proc::Tree::spawn(cmd).unwrap();
        let deadline = Instant::now();
        tree.leader_exit().unwrap().wait().unwrap();
        let result = hook.poll(&mut tree, deadline);
        assert!(
            finish(&mut tree, Instant::now() + CLEANUP)
                .unwrap()
                .success()
        );
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }

    #[cfg(unix)]
    fn hook(script: &str, seconds: u64) -> Plan {
        Plan {
            argv: vec!["sh".into(), "-c".into(), script.into()],
            timeout: Duration::from_secs(seconds),
        }
    }

    #[cfg(unix)]
    #[test]
    fn huge_timeout_fails_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let err = hook("touch ran", u64::MAX).run(dir.path()).unwrap_err();
        assert!(format!("{err:#}").contains("timeout_seconds"));
        assert!(!dir.path().join("ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn stderr_is_drained_but_only_its_tail_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let err = hook("echo first >&2; dd if=/dev/zero bs=1024 count=512 >&2 2>/dev/null; echo last >&2; exit 1", 10).run(dir.path()).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("last") && !message.contains("first") && message.len() < 9000);
    }

    #[cfg(unix)]
    #[test]
    fn descendants_holding_stderr_are_killed_on_timeout_and_immediate_exit() {
        for end in ["wait", "exit 0"] {
            let dir = tempfile::tempdir().unwrap();
            let start = Instant::now();
            let result = hook(&format!("sleep 30 & echo $! > pid; {end}"), 1).run(dir.path());
            assert!(start.elapsed() < Duration::from_secs(8));
            if end == "wait" {
                assert!(format!("{:#}", result.unwrap_err()).contains("timed out"));
            } else {
                result.unwrap();
            }
            let pid = std::fs::read_to_string(dir.path().join("pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            if let Some(id) = proc::identify(pid) {
                assert!(proc::wait_gone(id, Duration::from_secs(3)));
            }
        }
    }
}
