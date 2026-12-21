//! Service resources: long-running processes under the pod's supervisor.
//!
//! [`plan`] renders a service (`run` and `env` take `{{var}}`; `cwd` is a plain path relative to
//! the worktree root) into the request the supervisor gets and the ledger data. The environment is
//! not recorded: it may hold secrets, and teardown does not need it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::ServiceSpec;
use crate::proc::{self, ProcId};
use crate::supervisor::Start;
use crate::vars::Vars;

/// Ledger data of a service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    /// The command as it was started.
    pub(crate) run: Vec<String>,
    pub(crate) cwd: PathBuf,
    /// Where its output goes. Not recorded by older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) log: Option<PathBuf>,
    /// Its own process, set once started. On Unix also its process group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) process: Option<ProcId>,
    /// The boot of the system in which it was started ([`proc::boot_id`]). Not recorded by older
    /// versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot: Option<String>,
    /// A single start attempt, only while the process identity is not yet committed.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) receipt: Option<Attempt>,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scope: Option<proc::scope::Scope>,
}

/// A socket may disappear during StartGated. Keep the identity of the only
/// process that can still grant permission, even if its own record is replaced.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attempt {
    pub(crate) nonce: u64,
    pub(crate) supervisor: ProcId,
    pub(crate) boot: String,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Attempt {
    // Never replay an absolute path from another invocation: even an absolute
    // home can contain a worktree/.. component that no longer resolves.
    pub(crate) fn path(&self, store: &crate::pod::Store, pod: &str) -> PathBuf {
        store
            .pod_dir(pod)
            .join(format!("start-{:016x}.json", self.nonce))
    }

    pub(crate) fn require_gone(&self) -> Result<()> {
        if proc::boot_id().context("cannot identify the current boot")? != self.boot {
            return Ok(());
        }
        let pid = self.supervisor.pid;
        let start = proc::checked_start_token(pid)
            .with_context(|| format!("cannot verify that supervisor {pid} has exited"))?;
        anyhow::ensure!(
            start != Some(self.supervisor.start),
            "supervisor {pid} can still authorize the service start; retry after it exits"
        );
        Ok(())
    }
}

impl Record {
    /// The record of a planned service that was started as `process`.
    pub(crate) fn started(
        &self,
        process: ProcId,
        #[cfg(target_os = "linux")] confirmed: (String, Option<proc::scope::Scope>),
    ) -> Record {
        // Never probe the boot again: a transient failure would leave the
        // confirmed scope without the identity required for teardown.
        #[cfg(target_os = "linux")]
        let (boot, scope) = confirmed;
        Record {
            process: Some(process),
            #[cfg(target_os = "linux")]
            boot: Some(boot),
            #[cfg(not(target_os = "linux"))]
            boot: proc::boot_id(),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            receipt: None,
            #[cfg(target_os = "linux")]
            scope,
            ..self.clone()
        }
    }

    /// Whether the system was rebooted since: then nothing of it runs any more, and whatever has its
    /// pid or process group is somebody else's.
    pub(crate) fn is_of_another_boot(&self) -> bool {
        self.boot.is_some() && proc::boot_id().is_some_and(|now| self.boot != Some(now))
    }
}

/// A rendered service: the supervisor's request and the intent's ledger data.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) start: Start,
    pub(crate) record: Record,
}

/// Where the output of service `name` goes, in the pod directory `pod_dir`. The prefix keeps it
/// apart from the supervisor's own log and from Windows device names (`con`, `nul`).
pub(crate) fn log_path(pod_dir: &Path, name: &str) -> PathBuf {
    pod_dir.join("logs").join(format!("service-{name}.log"))
}

/// Where the output of a recorded service is: as recorded, or where versions that did not record
/// it wrote it.
pub(crate) fn recorded_log(record: Option<&Record>, pod_dir: &Path, name: &str) -> PathBuf {
    record
        .and_then(|r| r.log.clone())
        .unwrap_or_else(|| pod_dir.join("logs").join(format!("{name}.log")))
}

pub(crate) fn plan(spec: &ServiceSpec, root: &Path, vars: &Vars, pod_dir: &Path) -> Result<Plan> {
    plan_inner(spec, root, vars, pod_dir).with_context(|| format!("service {:?}", spec.name))
}

fn plan_inner(spec: &ServiceSpec, root: &Path, vars: &Vars, pod_dir: &Path) -> Result<Plan> {
    let run = vars.render_all(&spec.run).context("run")?;
    let env = spec
        .env
        .iter()
        .map(|(key, value)| {
            let value = vars.render(value).with_context(|| format!("env.{key}"))?;
            Ok((key.clone(), value))
        })
        .collect::<Result<_>>()?;
    let cwd = match &spec.cwd {
        Some(dir) => root.join(dir),
        None => root.to_path_buf(),
    };
    let log = log_path(pod_dir, &spec.name);
    Ok(Plan {
        start: Start {
            name: spec.name.clone(),
            run: run.clone(),
            cwd: cwd.clone(),
            env,
            log: log.clone(),
        },
        record: Record {
            run,
            cwd,
            log: Some(log),
            process: None,
            boot: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            receipt: None,
            #[cfg(target_os = "linux")]
            scope: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn renders_run_and_env_but_records_no_env() {
        let mut vars = Vars::new();
        vars.set("port.web", "8003");
        let spec = ServiceSpec {
            name: "vite".into(),
            run: vec![
                "npx".into(),
                "vite".into(),
                "--port".into(),
                "{{port.web}}".into(),
            ],
            cwd: Some("frontend".into()),
            env: BTreeMap::from([("SECRET".into(), "s-{{port.web}}".into())]),
        };
        let root = Path::new("/wt");
        let plan = plan(&spec, root, &vars, Path::new("/home/pods/p")).unwrap();
        assert_eq!(plan.start.run[3], "8003");
        assert_eq!(plan.start.env["SECRET"], "s-8003");
        assert_eq!(plan.start.cwd, root.join("frontend"));
        assert_eq!(
            plan.start.log,
            Path::new("/home/pods/p")
                .join("logs")
                .join("service-vite.log")
        );
        assert_eq!(plan.record.log.as_ref(), Some(&plan.start.log));
        let json = serde_json::to_string(&plan.record).unwrap();
        assert!(!json.contains("s-8003"), "{json}");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_matching_writer_only_blocks_the_same_boot() {
        let mut attempt = Attempt {
            nonce: 1,
            supervisor: proc::identify(std::process::id()).unwrap(),
            boot: proc::boot_id().unwrap(),
        };
        assert!(attempt.require_gone().is_err());
        attempt.boot.push_str("-other");
        attempt.require_gone().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_confirmed_scope_keeps_the_receipt_boot_without_another_probe() {
        let planned: Record = serde_json::from_str(r#"{"run":["test"],"cwd":"/wt"}"#).unwrap();
        let process = ProcId {
            pid: 123,
            start: 456,
        };
        // Deliberately unlike the host boot: an independent probe would
        // overwrite the verified value even when that probe succeeds.
        let boot = "verified-receipt-boot";
        let scope = serde_json::json!({
            "token": "0123456789abcdef", "invocation": vec![1u8; 16],
            "group": "/app.slice/branchpod-0123456789abcdef.scope"
        });
        let confirmed = (
            boot.to_owned(),
            Some(serde_json::from_value(scope.clone()).unwrap()),
        );
        let created = serde_json::to_value(planned.started(process, confirmed)).unwrap();
        assert_eq!(created["boot"], boot);
        assert_eq!(created["scope"], scope);
    }

    #[test]
    fn a_record_without_a_log_means_the_old_place() {
        let dir = Path::new("/home/pods/p");
        let old: Record = serde_json::from_str(r#"{ "run": ["x"], "cwd": "/wt" }"#).unwrap();
        let old_place = dir.join("logs").join("web.log");
        assert_eq!(recorded_log(Some(&old), dir, "web"), old_place);
        assert_eq!(recorded_log(None, dir, "web"), old_place);
        let new = Record {
            log: Some(log_path(dir, "web")),
            ..old
        };
        assert_eq!(recorded_log(Some(&new), dir, "web"), log_path(dir, "web"));
    }

    #[test]
    fn unknown_variables_name_the_service() {
        let spec = ServiceSpec {
            name: "vite".into(),
            run: vec!["x".into(), "{{port.nope}}".into()],
            cwd: None,
            env: BTreeMap::new(),
        };
        let err = format!(
            "{:#}",
            plan(&spec, Path::new("/wt"), &Vars::new(), Path::new("/p")).unwrap_err()
        );
        assert!(
            err.contains("service \"vite\"") && err.contains("port.nope"),
            "{err}"
        );
    }
}
