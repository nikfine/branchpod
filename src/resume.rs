//! `bp up` on a pod that is there already: starts what does not run any more, after a reboot or a
//! crash, and destroys nothing.
//!
//! Only a pod that a `bp up` finished, from the config as it is now and in this very worktree, is
//! resumed ([`plan`]); for any other one `up` asks for `bp down` first. Files and ports stay as they are.
//! Whether a command's resource runs is unknown, so its `start` is run every time, and one without
//! it is left alone. Services are started again under their supervisor, or under a new one if it is
//! gone; those that run are not touched.
//!
//! Interrupted or failed at any point, what is recorded can be torn down, and resumed again.

use std::fmt;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{Config, ReadinessSpec};
use crate::ledger::{Kind, ResourceState, Status};
use crate::mark;
use crate::pod::{PodMeta, Store, Unfinished};
use crate::supervisor::{self, Launcher};
use crate::up::{self, Item, Journal, Outcome, Report};
use crate::vars::Vars;
use crate::worktree::Worktree;
use crate::{commands, control, down, ports, proc, services, status};

/// Why a pod cannot be resumed and has to be taken down first.
#[derive(Debug, Default)]
pub(crate) struct DownFirst {
    pub(crate) reason: String,
    /// The resources that are recorded, for the text.
    pub(crate) listing: Option<String>,
    /// All that is wrong is that the config is another one: the pod may well be in use.
    pub(crate) config_changed: bool,
    /// What to think of before `bp down`, see [`before_down`].
    pub(crate) caution: Option<String>,
}

impl fmt::Display for DownFirst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)?;
        match &self.listing {
            Some(listing) => write!(f, ":\n{listing}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for DownFirst {}

/// The supervisor of the pod hangs. Nothing has to be taken down: once its process is gone, `up`
/// starts another one.
#[derive(Debug)]
pub(crate) struct Hangs {
    reason: String,
    /// From [`status::hang`]; `up` comes after it.
    pub(crate) way_out: String,
}

impl fmt::Display for Hangs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Hangs {}

pub(crate) fn down_first(reason: impl Into<String>) -> anyhow::Error {
    DownFirst {
        reason: reason.into(),
        ..DownFirst::default()
    }
    .into()
}

/// For an `error` that may advise `bp down` of pod `id`: with what to think of before that. If it would hit
/// the pod of another home, that is the error instead.
pub(crate) fn before_down(mut error: anyhow::Error, store: &Store, id: &str) -> anyhow::Error {
    let Some(refusal) = error.downcast_mut::<DownFirst>() else {
        return error;
    };
    let look = || match store.meta(id)? {
        Some(meta) => mark::before_down(store, &meta),
        None => Ok((false, None)),
    };
    match look() {
        Ok((_, caution)) => refusal.caution = caution,
        Err(e) => return e,
    }
    error
}

/// What to do about a command of the pod.
#[derive(Debug)]
enum Start {
    Run(Vec<String>),
    /// It has something to destroy, but no `start`.
    Unknown,
    /// It created nothing that could run.
    Nothing,
}

#[derive(Debug)]
struct Plan<'a> {
    ports: Vec<(String, u16)>,
    commands: Vec<(String, Start)>,
    readiness: Option<(&'a ReadinessSpec, Vars)>,
    services: Vec<Service>,
}

#[derive(Debug)]
struct Service {
    plan: services::Plan,
    resource: ResourceState,
    record: services::Record,
}

/// Brings pod `id` up again. `resources` are those that are not destroyed. The caller holds the pod
/// lock. `on_item` is called as in [`up::up`].
pub(crate) fn resume(
    store: &Store,
    wt: &Worktree,
    config: &Config,
    launcher: &Launcher,
    id: &str,
    resources: &[ResourceState],
    on_item: &mut dyn FnMut(&Item),
) -> Result<Report> {
    let Some(meta) = store.meta(id)? else {
        bail!("pod {id} has resources recorded, but its pod.json is missing");
    };
    let plan = match plan(config, wt, &store.pod_dir(&meta.id), &meta, resources) {
        Ok(plan) => plan,
        Err(e) => {
            let refusal: DownFirst = e.downcast()?;
            if refusal.config_changed {
                // The cause alone: what the pod has is no part of it.
                return Err(refusal.into());
            }
            return Err(DownFirst {
                reason: format!(
                    "pod {} already has resources recorded, and {}",
                    meta.id, refusal.reason
                ),
                listing: Some(up::listing(resources).trim_end().to_owned()),
                ..refusal
            }
            .into());
        }
    };

    // Before anything is started; looked at again once the commands have been.
    if !plan.services.is_empty() && !Supervision::find(&meta, resources)?.alive {
        launcher.preflight().context("cannot run services")?;
    }

    let mut report = Report {
        outcome: Outcome::AlreadyUp,
        pod: meta,
        resources: None,
        warnings: Vec::new(),
    };
    // For `down`. They may have changed without making the config another one.
    let plugins = config.plugins();
    if report.pod.plugins != plugins {
        report.pod.plugins = plugins;
        if let Err(e) = store.write_meta(&report.pod) {
            let warning = format!("`branchpod down` will not use the changed plugins: {e:#}");
            report.warnings.push(warning);
        }
    }
    if let Err(e) = start(store, wt, launcher, plan, resources, &mut report, on_item) {
        let id = &report.pod.id;
        let text = if e.is::<Hangs>() || e.is::<supervisor::Denied>() {
            // `down` would wait for the supervisor, or not be let through either.
            format!("pod {id} is not up again")
        } else if let Some(caution) = &report.pod.caution {
            format!("pod {id} is not up again; before you take it down: {caution}")
        } else {
            let path = up::quote(&wt.root);
            format!("pod {id} is not up again (`branchpod down {path}` removes it)")
        };
        return Err(e.context(text));
    }
    Ok(report)
}

/// Reconstruct the context for `exec` and `up` without starting anything. Only `up` needs
/// `start` rendered, at the point where later commands' outputs are not yet visible.
pub(crate) fn preflight<'a>(
    config: &Config,
    wt: &Worktree,
    meta: &PodMeta,
    resources: &'a [ResourceState],
    mut on_command: impl FnMut(&crate::config::CommandSpec, &commands::Record, &Vars) -> Result<()>,
) -> Result<Restored<'a>> {
    match meta.unfinished {
        None => {}
        Some(Unfinished::Up) => return Err(down_first("`branchpod up` did not finish")),
        Some(Unfinished::Down) => return Err(down_first("`branchpod down` did not finish")),
        Some(Unfinished::Other) => {
            return Err(down_first("another `branchpod` command did not finish"));
        }
    }
    same_worktree(meta, wt)?;
    if meta.config_hash.as_ref() != Some(&config.hash) {
        return Err(DownFirst {
            reason: format!(
                "the config has changed since pod {} was created; the new one takes effect \
                 after `down` and `up`",
                meta.id
            ),
            config_changed: true,
            ..DownFirst::default()
        }
        .into());
    }
    for r in resources {
        // Services and their supervisor can be started again, whatever came of them.
        let startable = matches!(r.kind, Kind::Service | Kind::Supervisor);
        if r.status != Status::Live && !startable {
            return Err(down_first(format!(
                "{} {:?} is {}",
                r.kind, r.name, r.status
            )));
        }
    }

    let find = |kind, name: &str| {
        let found = resources.iter().find(|r| r.kind == kind && r.name == name);
        found.ok_or_else(|| down_first(format!("{kind} {name:?} is not recorded")))
    };
    let mut vars = up::builtin_vars(&meta.id, wt);
    let mut ports = Vec::new();
    for name in config.port.keys() {
        let ports::Record { port } = down::data(find(Kind::Port, name)?)?;
        vars.set(format!("port.{name}"), port.to_string());
        ports.push((name.clone(), port));
    }

    for spec in &config.command {
        let record: commands::Record = down::data(find(Kind::Command, &spec.name)?)?;
        commands::export(&spec.name, &record, &mut vars);
        on_command(spec, &record, &vars)?;
    }
    let mut services = Vec::new();
    for spec in &config.service {
        services.push(find(Kind::Service, &spec.name)?);
    }
    Ok(Restored {
        vars,
        ports,
        services,
    })
}

pub(crate) struct Restored<'a> {
    pub(crate) vars: Vars,
    ports: Vec<(String, u16)>,
    services: Vec<&'a ResourceState>,
}

/// Renders what is to be started from the config and what is recorded. Fails with [`DownFirst`] if
/// the pod is not of this config or not of this worktree, or is not complete. Nothing is changed.
fn plan<'a>(
    config: &'a Config,
    wt: &Worktree,
    pod_dir: &Path,
    meta: &PodMeta,
    resources: &[ResourceState],
) -> Result<Plan<'a>> {
    let mut commands = Vec::new();
    let restored = preflight(config, wt, meta, resources, |spec, record, vars| {
        let start = match (&spec.start, &record.destroy) {
            (Some(_), _) => Start::Run(
                commands::render_start(spec, vars)
                    .with_context(|| format!("command {:?}", spec.name))?,
            ),
            (None, Some(_)) => Start::Unknown,
            (None, None) => Start::Nothing,
        };
        commands.push((spec.name.clone(), start));
        Ok(())
    })?;
    let Restored {
        vars,
        ports,
        services: records,
    } = restored;
    let mut services = Vec::new();
    for (spec, resource) in config.service.iter().zip(records) {
        services.push(Service {
            plan: services::plan(spec, &wt.root, &vars, pod_dir)?,
            record: down::data(resource)?,
            resource: resource.clone(),
        });
    }
    Ok(Plan {
        ports,
        commands,
        readiness: config.readiness.as_ref().map(|spec| (spec, vars)),
        services,
    })
}

/// Whether this is the worktree the pod was created for, not a new one at the same path.
fn same_worktree(meta: &PodMeta, wt: &Worktree) -> Result<()> {
    match &meta.mark {
        None => Err(down_first(
            "it was created by a version of branchpod that did not mark its worktree",
        )),
        Some(mark) => match mark.is_on(wt)? {
            Some(true) => Ok(()),
            Some(false) => Err(down_first(
                "the worktree has the mark of another pod: one that was made over this one, or in a new \
                 worktree at the same path",
            )),
            None => Err(down_first(
                "the worktree does not have the mark of the pod: it is probably a new one at the same path",
            )),
        },
    }
}

/// What has become of the supervisor of a pod with services.
struct Supervision {
    /// As recorded.
    record: supervisor::Record,
    observed: status::Supervisor,
    /// Otherwise it is gone.
    alive: bool,
}

impl Supervision {
    /// Fails with [`Hangs`], [`supervisor::Denied`] or [`DownFirst`] if it neither works nor is gone.
    fn find(meta: &PodMeta, resources: &[ResourceState]) -> Result<Supervision> {
        use status::Supervisor::{Gone, NotStarted, Running};
        let record = status::supervisor_record(resources);
        let observed = status::observe(record.as_ref());
        if let status::Supervisor::Denied { error } = observed {
            return Err(anyhow!(error).context(supervisor::Denied::to(&meta.id)));
        }
        let process = record.as_ref().and_then(|r| r.process);
        let alive = match observed {
            // One whose process was not recorded could not be waited for by `bp down`.
            Running(_) if process.is_some() => Some(true),
            Gone | NotStarted => Some(false),
            _ => None,
        };
        match (record, alive) {
            (Some(record), Some(alive)) => Ok(Supervision {
                record,
                observed,
                alive,
            }),
            _ => {
                let reason = format!("the supervisor of pod {} cannot be used as it is", meta.id);
                Err(match status::hang(&observed, process) {
                    Some(way_out) => Hangs { reason, way_out }.into(),
                    None => down_first(reason),
                })
            }
        }
    }

    /// Whether the service runs, and all that is needed to stop it is recorded.
    fn runs(&self, service: &Service) -> bool {
        let runtime = status::service_runtime(&service.resource, &self.observed, proc::is_running);
        self.alive
            && service.resource.status == Status::Live
            && runtime.state == status::State::Running
    }
}

/// Starts what does not run.
fn start(
    store: &Store,
    wt: &Worktree,
    launcher: &Launcher,
    plan: Plan<'_>,
    resources: &[ResourceState],
    report: &mut Report,
    on_item: &mut dyn FnMut(&Item),
) -> Result<()> {
    let mut item = |kind, name: &str, detail: String, took| {
        on_item(&Item {
            kind,
            name: name.to_owned(),
            detail,
            took,
        });
    };
    for (name, port) in &plan.ports {
        item(Kind::Port, name, port.to_string(), None);
    }
    for (name, start) in &plan.commands {
        match start {
            Start::Run(argv) => {
                let started = Instant::now();
                let _step =
                    tracing::info_span!("start", kind = "command", name = name.as_str()).entered();
                commands::start(name, argv, &wt.root)?;
                item(
                    Kind::Command,
                    name,
                    "started".into(),
                    Some(started.elapsed()),
                );
            }
            Start::Unknown => {
                item(
                    Kind::Command,
                    name,
                    "left as it is (no `start`)".into(),
                    None,
                );
            }
            Start::Nothing => {}
        }
    }

    if plan.services.is_empty() {
        return Ok(());
    }
    // Commands take their time, and services may have ended meanwhile.
    let inspect = || -> Result<_> {
        let supervision = Supervision::find(&report.pod, resources)?;
        let (running, stopped): (Vec<_>, Vec<_>) =
            plan.services.iter().partition(|s| supervision.runs(s));
        Ok((supervision, running, stopped))
    };
    let (mut supervision, mut running, mut stopped) = inspect()?;
    if !stopped.is_empty()
        && let Some((spec, vars)) = plan.readiness
    {
        // Missing command output matters only when the hook actually has to run.
        crate::readiness::plan(spec, &vars)?.run(&wt.root)?;
        // A service or the supervisor may have exited during the hook. Report only the
        // fresh observation, and do not run the hook again for newly stopped services.
        (supervision, running, stopped) = inspect()?;
    }
    for service in running {
        item(
            Kind::Service,
            &service.resource.name,
            "already running".into(),
            None,
        );
    }
    if stopped.is_empty() {
        return Ok(());
    }

    report.outcome = Outcome::Restarted;
    let id = &report.pod.id;
    let mut journal = Journal::open(store, id)?;
    let in_charge = if supervision.alive {
        supervision.record.clone()
    } else {
        // Do not replace a supervisor that could still release a gated start.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        for service in &stopped {
            if let Some(attempt) = &service.record.receipt {
                attempt.require_gone()?;
            }
        }
        control::remove_stale(&supervision.record.endpoint)?;
        up::start_supervisor(
            store,
            id,
            launcher,
            &mut journal,
            on_item,
            &mut report.warnings,
        )?
    };
    let supervisor = supervision.alive.then_some(&supervision.record);
    for service in stopped {
        // What is left of it: children, or all of it if it outlived its supervisor (Unix).
        let name = &service.resource.name;
        down::stop_service(store, id, supervisor, name, &service.record)
            .with_context(|| format!("service {name:?}"))?;
        up::start_service(store, id, &in_charge, &service.plan, &mut journal, on_item)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::ledger::{Event, Ledger};
    use crate::pod;
    use crate::proc::ProcId;
    use crate::report::{Code, Failure};
    use crate::test_support::{Reaper, git_ok, long_running, reap_pod, wait_for_log};
    use crate::up::tests::{Ran, Repo, echo, repo, resources, run};

    /// A command line that adds to the file `started` of the worktree; before that, it runs `hook` if
    /// that is there.
    fn note() -> Vec<String> {
        if cfg!(windows) {
            let script = "if exist hook.cmd (call hook.cmd) else (echo x>>started)";
            vec!["cmd".into(), "/d".into(), "/c".into(), script.into()]
        } else {
            let script = "if [ -e hook ]; then . ./hook; fi; echo x>>started";
            vec!["sh".into(), "-c".into(), script.into()]
        }
    }

    /// The hook that makes the command fail.
    fn failing_hook(r: &Repo) -> std::path::PathBuf {
        let (name, text) = if cfg!(windows) {
            ("hook.cmd", "@echo boom 1>&2\r\n@exit 3\r\n")
        } else {
            ("hook", "echo boom >&2; exit 3\n")
        };
        let path = r.linked.join(name);
        fs::write(&path, text).unwrap();
        path
    }

    fn toml(argv: &[String]) -> String {
        serde_json::to_string(argv).unwrap()
    }

    /// Ports, files and a command with `start`, and the services `names`.
    fn config(names: &[&str]) -> String {
        let mut text = format!(
            "version = 1\n\
             [port.web]\nrange = [41000, 41999]\n\
             [[file]]\npath = '.env'\nmode = 'template'\n\
             [[file]]\npath = 'absent'\nmode = 'copy'\noptional = true\n\
             [[command]]\nname = 'app'\ncreate = {}\nstart = {}\ndestroy = {}\n",
            echo("id-{{port.web}}"),
            toml(&note()),
            echo("gone"),
        );
        for name in names {
            let run = toml(&long_running(&format!("{name}-up")));
            text += &format!("[[service]]\nname = '{name}'\nrun = {run}\n");
        }
        text
    }

    fn setup() -> Repo {
        let r = repo();
        fs::write(r.main.join(".env"), "URL={{port.web}}\n").unwrap();
        r
    }

    fn id(r: &Repo) -> String {
        pod::pod_id(&r.linked)
    }

    /// Brings the pod up; what is recorded by then is killed at the end of the test.
    fn up(r: &Repo, config: &str) -> (Result<Ran>, Reaper) {
        let report = run(r, config);
        (report, reap_pod(&r.store, &id(r)))
    }

    fn process(r: &Repo, name: &str) -> ProcId {
        let state = resources(r);
        let found = state
            .iter()
            .rfind(|s| s.name == name && matches!(s.kind, Kind::Service | Kind::Supervisor));
        serde_json::from_value(found.unwrap().data["process"].clone()).unwrap()
    }

    fn wait_for_service(r: &Repo, name: &str) {
        let log = services::log_path(&r.store.pod_dir(&id(r)), name);
        wait_for_log(&log, &format!("{name}-up"));
    }

    fn ledger(r: &Repo) -> String {
        fs::read_to_string(r.store.ledger_path(&id(r))).unwrap()
    }

    /// How many times `start` of the command was run.
    fn starts(r: &Repo) -> usize {
        fs::read_to_string(r.linked.join("started")).map_or(0, |t| t.lines().count())
    }

    /// Kills a supervisor and its service, which can outlive it on macOS.
    fn end(processes: [ProcId; 2]) {
        for process in processes {
            proc::kill(process).unwrap();
            assert!(proc::wait_gone(process, Duration::from_secs(10)));
        }
    }

    fn down(r: &Repo) {
        let meta = r.store.find_by_worktree(&r.linked).unwrap().unwrap();
        let report = down::teardown(&r.store, &meta).unwrap();
        assert!(report.is_clean(), "{report:?}");
    }

    #[test]
    fn a_pod_whose_processes_are_gone_is_brought_up_again() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        let first = first.unwrap();
        assert_eq!((first.report.outcome, starts(&r)), (Outcome::Created, 0));
        let (sup, web) = (process(&r, "supervisor"), process(&r, "web"));
        // From then on it writes nothing, so on macOS it outlives its supervisor.
        wait_for_service(&r, "web");
        proc::kill(sup).unwrap();
        assert!(proc::wait_gone(sup, Duration::from_secs(10)));
        // Nothing is created anew: what was edited stays.
        fs::write(r.linked.join(".env"), "edited").unwrap();

        let (again, _reaper) = up(&r, &config);
        let again = again.unwrap();
        assert_eq!((again.report.outcome, starts(&r)), (Outcome::Restarted, 1));
        assert!(!proc::is_running(web), "it was stopped first");
        let (new_sup, new_web) = (process(&r, "supervisor"), process(&r, "web"));
        assert!(new_sup != sup && proc::is_running(new_sup));
        assert!(new_web != web && proc::is_running(new_web));
        assert_eq!(fs::read_to_string(r.linked.join(".env")).unwrap(), "edited");
        let item = |kind: Kind, report: &Ran| {
            let found = report.items.iter().find(|i| i.kind == kind);
            found.unwrap().detail.clone()
        };
        assert_eq!(item(Kind::Port, &again), item(Kind::Port, &first));
        assert!(resources(&r).iter().all(|s| s.status == Status::Live));
        assert_eq!(again.report.pod.unfinished, None);

        down(&r);
        assert!(!proc::is_running(new_web) && !proc::is_running(new_sup));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn sweep(r: &Repo) -> crate::gc::ServiceSweep {
        use crate::gc::{self, ServiceSweep};
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match gc::collect(&r.store, &id(r), &mut Default::default(), |_| {
                panic!("teardown")
            })
            .unwrap()
            {
                Some(gc::Outcome::Services(Ok(ServiceSweep::Busy)))
                    if Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Some(gc::Outcome::Services(result)) => return result.unwrap(),
                _ => panic!("expected a service sweep"),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn gc_requires_supervisor_exit_and_preserves_resume() {
        use crate::gc::ServiceSweep::{Checked, Left};
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        let meta = first.unwrap().report.pod;
        wait_for_service(&r, "web");
        let sup = status::supervisor_record(&resources(&r)).unwrap();
        let web = process(&r, "web");
        control::remove_stale(&sup.endpoint).unwrap();
        let before = ledger(&r);
        assert!(matches!(sweep(&r), Checked(v) if v.is_empty()));
        assert_eq!(ledger(&r), before);
        assert!(proc::is_running(web));
        let sup = sup.process.unwrap();
        proc::kill(sup).unwrap();
        assert!(proc::wait_gone(sup, Duration::from_secs(10)));
        meta.mark.as_ref().unwrap().remove().unwrap();
        assert!(matches!(sweep(&r), Left(_)));
        assert_eq!(ledger(&r), before);
        meta.mark
            .as_ref()
            .unwrap()
            .write(&meta.id, &r.store)
            .unwrap();
        fs::write(r.linked.join(".env"), "edited").unwrap();
        assert!(
            matches!(sweep(&r), Checked(v) if matches!(&v[..], [(name, Ok(()))] if name == "web"))
        );
        assert!(!proc::is_running(web));
        let state = resources(&r);
        let pending = state.iter().find(|r| r.kind == Kind::Service).unwrap();
        assert_eq!(pending.status, Status::Pending);
        for field in ["process", "boot", "receipt", "scope"] {
            assert!(pending.data.get(field).is_none());
        }
        let after = ledger(&r);
        assert!(matches!(sweep(&r), Checked(v) if v.is_empty()));
        assert_eq!(ledger(&r), after);
        assert_eq!(starts(&r), 0);
        let mut log = Ledger::open(&r.store.ledger_path(&id(&r))).unwrap();
        log.record(Kind::Service, "old", Event::Destroyed).unwrap();
        drop(log);
        r.store
            .write_meta(&meta.with(Some(Unfinished::Down)))
            .unwrap();
        assert!(
            crate::gc::collect(&r.store, &id(&r), &mut Default::default(), |_| panic!())
                .unwrap()
                .is_none()
        );
        assert!(run(&r, &config).unwrap_err().is::<DownFirst>());
        r.store.write_meta(&meta).unwrap();
        let (again, _reaper) = up(&r, &config);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
        assert_eq!(fs::read_to_string(r.linked.join(".env")).unwrap(), "edited");
        assert!(proc::is_running(process(&r, "web")));
        // A direct down after gc also accepts the pending service.
        end([process(&r, "supervisor"), process(&r, "web")]);
        assert!(matches!(sweep(&r), Checked(v) if matches!(&v[..], [(_, Ok(()))])));
        down(&r);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn gc_service_stays_degraded_if_resume_only_started_the_supervisor() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        let meta = first.unwrap().report.pod;
        let id = id(&r);
        wait_for_service(&r, "web");
        let sup = status::supervisor_record(&resources(&r)).unwrap();
        end([sup.process.unwrap(), process(&r, "web")]);
        assert!(
            matches!(sweep(&r), crate::gc::ServiceSweep::Checked(v) if matches!(&v[..], [(_, Ok(()))]))
        );
        control::remove_stale(&sup.endpoint).unwrap();
        up::start_supervisor(
            &r.store,
            &id,
            &crate::test_support::launcher(),
            &mut Journal::open(&r.store, &id).unwrap(),
            &mut |_| {},
            &mut Vec::new(),
        )
        .unwrap();
        let _new = reap_pod(&r.store, &id);
        let report = status::look(
            &r.store.pod_dir(&id),
            || {
                Ok(Some(status::Recorded {
                    meta: meta.clone(),
                    resources: resources(&r),
                }))
            },
            |_| None,
        )
        .unwrap()
        .unwrap();
        let health = serde_json::to_value(report.health).unwrap();
        assert_eq!(health["state"], "degraded");
        assert_eq!(health["problems"][0]["name"], "web");
        assert_eq!(health["problems"][0]["state"], "not_started");
        down(&r);
    }

    #[test]
    fn a_destroyed_service_requires_down_even_without_the_teardown_flag() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        assert_eq!(first.unwrap().report.pod.unfinished, None);
        let sup = status::supervisor_record(&resources(&r)).unwrap();
        supervisor::ask(
            &id(&r),
            &sup,
            &supervisor::Request::Stop { name: "web".into() },
        )
        .unwrap();
        Ledger::open(&r.store.ledger_path(&id(&r)))
            .unwrap()
            .record(Kind::Service, "web", Event::Destroyed)
            .unwrap();
        let before = ledger(&r);
        assert!(run(&r, &config).unwrap_err().is::<DownFirst>());
        assert_eq!(ledger(&r), before);
        down(&r);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn gc_recovers_a_lost_start_only_after_the_original_writer_exits() {
        use crate::gc::ServiceSweep::Checked;
        use std::os::unix::process::CommandExt;
        let r = setup();
        let (first, _reaper) = up(&r, &config(&[]));
        first.unwrap();
        let me = proc::identify(std::process::id()).unwrap();
        let gone = ProcId {
            start: me.start ^ 1,
            ..me
        };
        let mut ledger = Ledger::open(&r.store.ledger_path(&id(&r))).unwrap();
        let data = serde_json::json!({"endpoint":"unused", "process":gone});
        ledger
            .record(Kind::Supervisor, "supervisor", Event::Created { data })
            .unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let leader = proc::identify(child.id()).unwrap();
        let boot = proc::boot_id().unwrap();
        let attempt = services::Attempt {
            nonce: 1,
            supervisor: me,
            boot: boot.clone(),
        };
        let path = attempt.path(&r.store, &id(&r));
        let mut data = serde_json::json!({"cwd":r.linked,"run":["sleep"],"receipt":attempt});
        ledger
            .record(Kind::Service, "web", Event::Intent { data: data.clone() })
            .unwrap();
        let left = || assert!(matches!(sweep(&r), Checked(v) if matches!(&v[..], [(_, Err(_))])));
        left(); // No receipt yet; the original writer could still publish one.
        data["receipt"]["supervisor"] = serde_json::json!(gone);
        ledger
            .record(Kind::Service, "web", Event::Intent { data })
            .unwrap();
        drop(ledger);
        #[cfg(target_os = "linux")]
        {
            // An invalid invocation must never fall back to the matching group.
            let receipt = serde_json::json!({"process":leader,"boot":boot,"scope":{
                "token":"0000000000000001", "invocation":vec![0u8;16],
                "group":"/test/branchpod-0000000000000001.scope"}});
            fs::write(&path, receipt.to_string()).unwrap();
            left();
            assert!(child.try_wait().unwrap().is_none());
        }
        fs::write(
            path,
            serde_json::json!({"process":leader,"boot":boot}).to_string(),
        )
        .unwrap();
        let reaper = std::thread::spawn(move || child.wait().unwrap());
        assert!(matches!(sweep(&r), Checked(v) if matches!(&v[..], [(_, Ok(()))])));
        assert!(!reaper.join().unwrap().success());
    }

    #[test]
    fn a_healthy_pod_is_not_touched() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        let before = (ledger(&r), process(&r, "supervisor"), process(&r, "web"));
        let report = run(&r, &config).unwrap();
        assert_eq!(report.report.outcome, Outcome::AlreadyUp);
        let after = (ledger(&r), process(&r, "supervisor"), process(&r, "web"));
        assert_eq!(after, before);
        assert!(proc::is_running(before.1) && proc::is_running(before.2));
        // Whether its container runs is not known.
        assert_eq!(starts(&r), 1);
        down(&r);
    }

    fn wait_for_exit(r: &Repo, name: &str) {
        let endpoint = status::supervisor_record(&resources(r)).unwrap().endpoint;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !supervisor::services_within(&endpoint, Duration::from_secs(5))
            .unwrap()
            .iter()
            .any(|s| s.name == name && s.ended.is_some())
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn unused_readiness_does_not_require_command_output_on_resume() {
        let r = setup();
        let silent = if cfg!(windows) {
            "['cmd', '/d', '/c', 'exit 0']"
        } else {
            "['true']"
        };
        let config = format!(
            "version = 1\n[[command]]\nname = 'app'\ncreate = {silent}\nstart = {}\n\
            [readiness]\nrun = ['missing-hook', '{{{{command.app.stdout}}}}']\ntimeout_seconds = 5",
            toml(&note())
        );
        run(&r, &config).unwrap();
        assert_eq!(run(&r, &config).unwrap().report.outcome, Outcome::AlreadyUp);
        assert_eq!(starts(&r), 1);
        down(&r);
    }

    #[test]
    fn a_second_service_that_exits_during_readiness_is_also_restarted() {
        let r = setup();
        // `started` is written by command.start only on resume.
        let (run_hook, script) = if cfg!(windows) {
            (
                "['cmd', '/d', '/c', 'check.cmd']",
                "@if not exist started exit 0\r\n@echo x>>waiting\r\n:wait\r\n@if not exist release goto wait\r\n",
            )
        } else {
            (
                "['sh', 'check.cmd']",
                "test -e started || exit 0\necho x >>waiting\nwhile test ! -e release; do sleep 0.05; done\n",
            )
        };
        fs::write(r.linked.join("check.cmd"), script).unwrap();
        let config = format!(
            "{}[readiness]\nrun = {run_hook}\ntimeout_seconds = 30\n",
            config(&["one", "two"])
        );
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "one");
        wait_for_service(&r, "two");
        let (one, two) = (process(&r, "one"), process(&r, "two"));
        proc::kill(one).unwrap();
        wait_for_exit(&r, "one");
        let waiting = r.linked.join("waiting");
        let (again, _reaper) = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !waiting.exists() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(25));
                }
                proc::kill(two).unwrap();
                wait_for_exit(&r, "two");
                fs::write(r.linked.join("release"), "").unwrap();
            });
            up(&r, &config)
        });
        let again = again.unwrap();
        assert_eq!(fs::read_to_string(waiting).unwrap().lines().count(), 1);
        for (name, old) in [("one", one), ("two", two)] {
            assert_ne!(process(&r, name), old);
            let mut items = again
                .items
                .iter()
                .filter(|i| i.kind == Kind::Service && i.name == name);
            assert_ne!(items.next().unwrap().detail, "already running");
            assert!(items.next().is_none());
        }
        down(&r);
    }

    #[test]
    fn only_the_service_that_does_not_run_is_started() {
        let r = setup();
        let hook = if cfg!(windows) {
            "['cmd', '/d', '/c', 'if exist blocked (exit 3) else (echo x>>checked)']"
        } else {
            "['sh', '-c', 'test ! -e blocked || exit 3; echo x>>checked']"
        };
        let config = format!(
            "{}[readiness]\nrun = {hook}\ntimeout_seconds = 10\n",
            config(&["one", "two"])
        );
        let checks = || {
            fs::read_to_string(r.linked.join("checked"))
                .unwrap()
                .lines()
                .count()
        };
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "one");
        wait_for_service(&r, "two");
        let (sup, one, two) = (
            process(&r, "supervisor"),
            process(&r, "one"),
            process(&r, "two"),
        );
        assert_eq!(checks(), 1);
        assert_eq!(run(&r, &config).unwrap().report.outcome, Outcome::AlreadyUp);
        assert_eq!(checks(), 1);
        proc::kill(one).unwrap();
        wait_for_exit(&r, "one");

        let failure = r.linked.join("blocked");
        fs::write(&failure, "").unwrap();
        let err = run(&r, &config).err().unwrap();
        assert!(format!("{err:#}").contains("readiness"));
        assert_eq!(process(&r, "one"), one);
        fs::remove_file(failure).unwrap();
        let (again, _reaper) = up(&r, &config);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
        assert_eq!((process(&r, "supervisor"), process(&r, "two")), (sup, two));
        assert!(proc::is_running(two));
        assert!(process(&r, "one") != one && proc::is_running(process(&r, "one")));
        assert_eq!(checks(), 2);
        down(&r);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_recovers_an_unconfirmed_start_before_replacing_its_intent() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        let (sup, web) = (process(&r, "supervisor"), process(&r, "web"));
        let endpoint = status::supervisor_record(&resources(&r)).unwrap().endpoint;
        control::remove_stale(&endpoint).unwrap();

        // Roll the test pod back to the intent, before publication of the receipt.
        let text = ledger(&r);
        let mut lines: Vec<_> = text.lines().collect();
        lines.pop();
        let intent: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
        let attempt: services::Attempt =
            serde_json::from_value(intent["data"]["receipt"].clone()).unwrap();
        assert_eq!(attempt.supervisor, sup);
        let path = attempt.path(&r.store, &id(&r));
        assert!(!path.exists());
        let ledger_path = r.store.ledger_path(&id(&r));
        fs::write(&ledger_path, lines.join("\n") + "\n").unwrap();
        // Even if an interrupted restart already replaced the supervisor record,
        // the original writer can still release the child.
        let data = serde_json::json!({"endpoint":control::new_endpoint(&id(&r)).unwrap()});
        Ledger::open(&ledger_path)
            .unwrap()
            .record(Kind::Supervisor, "supervisor", Event::Intent { data })
            .unwrap();
        let before = ledger(&r);
        let error = run(&r, &config).unwrap_err();
        assert!(
            format!("{error:#}").contains("can still authorize"),
            "{error:#}"
        );
        assert_eq!(ledger(&r), before);
        assert!(proc::is_running(web));

        let receipt = serde_json::json!({"process":web, "boot":proc::boot_id()});
        fs::write(path, receipt.to_string()).unwrap();
        proc::kill(sup).unwrap();
        assert!(proc::wait_gone(sup, Duration::from_secs(10)));

        let (again, _reaper) = up(&r, &config);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
        assert!(!proc::is_running(web));
        assert!(proc::is_running(process(&r, "web")));
        down(&r);
    }

    /// At each record of a restart: what was started by then, or after it, is there.
    #[test]
    fn an_interrupted_restart_is_resumed_or_torn_down() {
        for lost in 1..=3 {
            let r = setup();
            let config = config(&["web"]);
            let (first, _reaper) = up(&r, &config);
            first.unwrap();
            let old = [process(&r, "supervisor"), process(&r, "web")];
            wait_for_service(&r, "web");
            end(old);
            let (again, _reaper) = up(&r, &config);
            again.unwrap();
            let started = [process(&r, "web"), process(&r, "supervisor")];

            let text = ledger(&r);
            let lines: Vec<&str> = text.lines().collect();
            let kept = lines[..lines.len() - lost].join("\n") + "\n";
            fs::write(r.store.ledger_path(&id(&r)), kept).unwrap();

            let (report, _reaper) = up(&r, &config);
            if lost == 3 {
                // The supervisor answers, but its process was not recorded.
                let err = report.unwrap_err();
                assert_eq!(Code::of(&err), Code::DownFirst, "{err:#}");
                assert!(format!("{err:#}").contains("cannot be used"), "{err:#}");
            } else {
                assert_eq!(report.unwrap().report.outcome, Outcome::Restarted);
                assert!(proc::is_running(process(&r, "web")));
                assert!(!proc::is_running(started[0]), "two of them");
                assert_eq!(process(&r, "supervisor"), started[1]);
            }
            down(&r);
            // One whose process was not recorded is not waited for.
            for process in started {
                assert!(proc::wait_gone(process, Duration::from_secs(10)));
            }
        }
    }

    #[test]
    fn a_failed_start_starts_no_services_and_can_be_repeated() {
        let r = setup();
        let good = config(&["web"]);
        let (first, _reaper) = up(&r, &good);
        first.unwrap();
        wait_for_service(&r, "web");
        end([process(&r, "supervisor"), process(&r, "web")]);
        let before = ledger(&r);
        let hook = failing_hook(&r);
        let err = run(&r, &good).unwrap_err();
        assert_eq!(Code::of(&err), Code::Failed, "{err:#}");
        let err = format!("{err:#}");
        assert!(
            err.contains("\"app\": start") && err.contains("boom"),
            "{err}"
        );
        assert!(err.contains("branchpod down"), "{err}");
        assert_eq!(ledger(&r), before);

        fs::remove_file(hook).unwrap();
        let (again, _reaper) = up(&r, &good);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);

        // So can a service that was not started: no reason either, whatever its status.
        let mut journal = Ledger::open(&r.store.ledger_path(&id(&r))).unwrap();
        journal
            .record(Kind::Service, "web", Event::failed("no"))
            .unwrap();
        drop(journal);
        let (again, _reaper) = up(&r, &good);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
        down(&r);
    }

    /// `git worktree remove` takes the mark along.
    #[test]
    fn a_new_worktree_at_the_same_path_is_not_the_pod() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        let sup = process(&r, "supervisor");
        end([sup, process(&r, "web")]);
        let before = ledger(&r);
        let linked = r.linked.to_str().unwrap();
        git_ok(&r.main, &["worktree", "remove", "--force", linked]);
        git_ok(&r.main, &["worktree", "add", "-q", linked, "feature"]);
        // Whatever is there.
        fs::write(r.linked.join(".env"), "mine").unwrap();

        let err = format!("{:#}", run(&r, &config).unwrap_err());
        assert!(
            err.contains("already has resources recorded") && err.contains("new one"),
            "{err}"
        );
        assert_eq!((ledger(&r), starts(&r)), (before, 0));
        assert_eq!(process(&r, "supervisor"), sup);
        down(&r);
        assert_eq!(fs::read_to_string(r.linked.join(".env")).unwrap(), "mine");
        assert!(r.store.meta(&id(&r)).unwrap().is_none());
    }

    #[test]
    fn the_mark_goes_with_the_pod() {
        let r = setup();
        let config = config(&[]);
        let git_dir = r
            .main
            .join(".git/worktrees")
            .join(r.linked.file_name().unwrap());
        let marked = || git_dir.join(".branchpod").exists();
        run(&r, &config).unwrap();
        assert!(marked());
        run(&r, &config).unwrap();
        let meta = r.store.meta(&id(&r)).unwrap().unwrap();
        down(&r);
        assert!(!marked());

        // Interrupted before anything was recorded, and once more: one mark, known to the pod.
        for _ in 0..2 {
            fs::remove_file(r.linked.join(".env")).ok();
            r.store
                .write_meta(&meta.with(Some(Unfinished::Up)))
                .unwrap();
            meta.mark
                .as_ref()
                .unwrap()
                .write(&meta.id, &r.store)
                .unwrap();
            run(&r, &config).unwrap();
            run(&r, &config).unwrap();
            down(&r);
            assert!(!marked());
        }

        // From a version that did not mark worktrees.
        run(&r, &config).unwrap();
        let mut meta = r.store.meta(&id(&r)).unwrap().unwrap();
        let mark = meta.mark.take();
        r.store.write_meta(&meta).unwrap();
        let err = format!("{:#}", run(&r, &config).unwrap_err());
        assert!(err.contains("did not mark"), "{err}");
        meta.mark = mark;
        r.store.write_meta(&meta).unwrap();
        // The worktree is gone.
        let linked = r.linked.to_str().unwrap();
        git_ok(&r.main, &["worktree", "remove", "--force", linked]);
        down(&r);
        assert!(!git_dir.exists());
    }

    /// Nothing is started for a pod that is not of this config, or not complete.
    #[test]
    fn what_does_not_match_has_to_be_taken_down_first() {
        let r = setup();
        let good = config(&[]);
        run(&r, &good).unwrap();
        let before = ledger(&r);
        let refused = |config: &str, reason: &str| {
            let started = starts(&r);
            let err = run(&r, config).unwrap_err();
            assert_eq!(Code::of(&err), Code::DownFirst, "{reason}: {err:#}");
            let err = format!("{err:#}");
            let changed = reason == "the config has changed";
            assert!(
                err.contains("already has resources recorded") != changed && err.contains(reason),
                "{reason}: {err}"
            );
            assert_eq!(starts(&r), started, "{reason}");
        };
        for changed in [
            good.replace("[41000, 41999]", "[41000, 41998]"),
            good.replace(&echo("gone"), &echo("other")),
            good.replace("optional = true", "optional = false"),
            format!("{good}[[command]]\nname = 'more'\ncreate = ['x']\n"),
        ] {
            assert_ne!(changed, good);
            refused(&changed, "the config has changed");
        }
        let same = format!("# Nothing new.\n{}", good.replace('\'', "\""));
        assert_eq!(run(&r, &same).unwrap().report.outcome, Outcome::AlreadyUp);

        let meta = r.store.meta(&id(&r)).unwrap().unwrap();
        for (other, reason) in [
            (
                meta.with(Some(Unfinished::Up)),
                "`branchpod up` did not finish",
            ),
            (
                meta.with(Some(Unfinished::Down)),
                "`branchpod down` did not finish",
            ),
            (
                PodMeta {
                    config_hash: None,
                    ..meta.clone()
                },
                "the config has changed",
            ),
        ] {
            r.store.write_meta(&other).unwrap();
            refused(&good, reason);
        }
        r.store.write_meta(&meta).unwrap();
        assert_eq!(ledger(&r), before);

        let path = r.store.ledger_path(&id(&r));
        let without: String = before
            .lines()
            .filter(|line| !line.contains("\"command\""))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, without).unwrap();
        refused(&good, "command \"app\" is not recorded");
        fs::write(&path, &before).unwrap();

        let mut journal = Ledger::open(&path).unwrap();
        journal
            .record(Kind::Command, "app", Event::failed("no"))
            .unwrap();
        refused(&good, "command \"app\" is failed");
    }

    /// It takes the request and does not answer: a second one must not be started beside it. Once it
    /// is gone, `up` alone is enough.
    #[test]
    fn a_supervisor_that_hangs_is_neither_used_nor_replaced() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        end([process(&r, "supervisor"), process(&r, "web")]);

        let endpoint = control::new_endpoint("test").unwrap();
        let server = control::Server::bind(&endpoint).unwrap();
        let record = supervisor::Record {
            endpoint,
            process: proc::identify(std::process::id()),
        };
        let mut journal = Ledger::open(&r.store.ledger_path(&id(&r))).unwrap();
        let data = serde_json::to_value(&record).unwrap();
        let created = Event::Created { data };
        journal
            .record(Kind::Supervisor, "supervisor", created)
            .unwrap();
        let before = ledger(&r);
        let failure = Failure::of_up(&run(&r, &config).unwrap_err(), &r.linked);
        // Not `down_first`: whoever goes by that would run `down`, which waits for the answer.
        assert_eq!(failure.code, Code::Failed);
        assert!(failure.message.contains("cannot be used"), "{failure:?}");
        let path = up::quote(&r.linked);
        let hint = format!(
            "the supervisor does not answer; if that does not change, end process {}\n\
             and then run it again: branchpod up {path}",
            std::process::id()
        );
        assert_eq!(failure.hint.unwrap(), hint);
        assert_eq!((ledger(&r), starts(&r)), (before, 0));
        drop(server);
    }

    /// Its process does not seem to run either, as where that may not be looked at. For Unix see
    /// `tests/denied.rs`.
    #[cfg(windows)]
    #[test]
    fn a_supervisor_that_denies_access_is_left_alone() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        end([process(&r, "supervisor"), process(&r, "web")]);

        let me = proc::identify(std::process::id()).unwrap();
        for process in [Some(me), Some(ProcId { start: 1, ..me }), None] {
            let endpoint = control::new_endpoint("test").unwrap();
            let server = control::Server::bind_denied(&endpoint).unwrap();
            let record = supervisor::Record { endpoint, process };
            let data = serde_json::to_value(&record).unwrap();
            let mut journal = Ledger::open(&r.store.ledger_path(&id(&r))).unwrap();
            journal
                .record(Kind::Supervisor, "supervisor", Event::Created { data })
                .unwrap();
            drop(journal);
            let meta = r.store.meta(&id(&r)).unwrap().unwrap();
            let before = ledger(&r);

            let failure = Failure::of_up(&run(&r, &config).unwrap_err(), &r.linked);
            assert_eq!(failure.code, Code::Failed);
            let hint = failure.hint.unwrap();
            for text in [&failure.message, &hint] {
                assert!(text.contains("outside of the sandbox"), "{text}");
                assert!(!text.contains("branchpod down"), "{text}");
            }

            let recorded = || status::Recorded {
                meta: meta.clone(),
                resources: resources(&r),
            };
            let pod_dir = r.store.pod_dir(&id(&r));
            let report = status::look(&pod_dir, || Ok(Some(recorded())), |_| None);
            let health = serde_json::to_value(report.unwrap().unwrap().health).unwrap();
            let hint = health["hint"].as_str().unwrap();
            assert!(hint.contains("outside of the sandbox"), "{hint}");
            assert!(!hint.contains("branchpod down"), "{hint}");

            let err = down::teardown(&r.store, &meta).unwrap_err();
            assert!(err.is::<supervisor::Denied>(), "{err:#}");
            assert_eq!((ledger(&r), starts(&r)), (before, 0));
            assert_eq!(r.store.meta(&id(&r)).unwrap(), Some(meta));
            assert!(r.linked.join(".env").exists());
            drop(server);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a systemd user manager with PIDFDs and cgroup v2"]
    fn linux_scope_survives_the_leader_until_resume_or_down() {
        orphaned_descendant(true);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gated_linux_start_preserves_the_service_and_recovers_its_group() {
        orphaned_descendant(false);
    }

    #[cfg(target_os = "linux")]
    fn orphaned_descendant(escape: bool) {
        let r = setup();
        let dir = r.linked.join("frontend");
        fs::create_dir(&dir).unwrap();
        // The orphan makes no pipe writes. With setsid neither the service
        // group nor PDEATHSIG can reach it.
        let config = r#"version = 1
[[service]]
name = 'web'
cwd = 'frontend'
env.CHECK = 'from config'
run = ['sh', '-c', '''echo "$$:$1:$CHECK" >> starts
(setsid sh -c 'echo $$ > child; exec sleep 90' &)
exec sleep 90''', 'test', '$literal value']
"#;
        let config = if escape {
            config.to_owned()
        } else {
            config.replace("setsid ", "")
        };
        let mut previous = None;
        let mut reapers = Vec::new();
        // Exercise gc, then resume without gc, then down.
        for attempt in 1..=3 {
            let (result, mut reaper) = up(&r, &config);
            result.unwrap();
            if let Some(old) = previous {
                assert!(!proc::is_running(old));
            }
            let web = process(&r, "web");
            let sup = process(&r, "supervisor");
            let state = resources(&r);
            let data = &state.iter().find(|s| s.name == "web").unwrap().data;
            let group = data["scope"]["group"].as_str();
            assert!(!escape || group.is_some(), "scope not recorded");
            let deadline = Instant::now() + Duration::from_secs(10);
            let pid = loop {
                if let Ok(text) = fs::read_to_string(dir.join("child"))
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    break pid;
                }
                assert!(Instant::now() < deadline, "no detached descendant");
                std::thread::sleep(Duration::from_millis(25));
            };
            let child = proc::identify(pid).unwrap();
            reaper.0.push(child);
            // SAFETY: getsid queries only this synthetic child.
            assert_eq!(
                unsafe { libc::getsid(pid as _) },
                if escape { pid } else { web.pid } as i32
            );
            if let Some(group) = group {
                for id in [web, child] {
                    let cgroup = fs::read_to_string(format!("/proc/{}/cgroup", id.pid)).unwrap();
                    assert!(cgroup.lines().any(|line| line == format!("0::{group}")));
                }
            }
            let starts = fs::read_to_string(dir.join("starts")).unwrap();
            assert_eq!(starts.lines().count(), attempt);
            assert!(starts.ends_with(&format!("{}:$literal value:from config\n", web.pid)));
            fs::remove_file(dir.join("child")).unwrap();
            proc::kill(sup).unwrap();
            assert!(proc::wait_gone(sup, Duration::from_secs(5)));
            assert!(proc::wait_gone(web, Duration::from_secs(5)));
            assert!(proc::is_running(child));
            if attempt == 1 {
                let crate::gc::ServiceSweep::Checked(results) = sweep(&r) else {
                    panic!("expected service result")
                };
                assert_eq!(results.len(), 1);
                if group.is_some() {
                    assert!(results[0].1.is_ok(), "{results:?}");
                    assert!(!proc::is_running(child));
                } else {
                    // A plain group without its leader cannot be verified by gc.
                    assert!(results[0].1.is_err());
                    assert!(proc::is_running(child));
                }
            }
            previous = Some(child);
            // Keep the reaper until the next up or down.
            reapers.push(reaper);
        }
        down(&r);
        assert!(!proc::is_running(previous.unwrap()));
    }

    /// A real one, stopped by a signal. What it ran goes on, or has ended like it.
    #[cfg(unix)]
    #[test]
    fn up_is_enough_once_a_supervisor_that_hung_was_ended() {
        for survives in [true, false] {
            let r = setup();
            let config = config(&["web"]);
            let (first, _reaper) = up(&r, &config);
            first.unwrap();
            wait_for_service(&r, "web");
            fs::write(r.linked.join(".env"), "edited").unwrap();
            let (sup, web) = (process(&r, "supervisor"), process(&r, "web"));
            // SAFETY: plain system call on a process of ours, which the reaper kills.
            assert_eq!(unsafe { libc::kill(sup.pid as _, libc::SIGSTOP) }, 0);
            // The signal takes effect a moment after that.
            let endpoint = status::supervisor_record(&resources(&r)).unwrap().endpoint;
            let wait = Duration::from_millis(200);
            while supervisor::services_within(&endpoint, wait).is_ok() {}

            let err = run(&r, &config).unwrap_err();
            let hint = Failure::of_up(&err, &r.linked).hint.unwrap();
            assert!(
                hint.contains(&format!("end process {}\n", sup.pid)) && !hint.contains("down"),
                "{hint}"
            );
            let recorded = || status::Recorded {
                meta: r.store.meta(&id(&r)).unwrap().unwrap(),
                resources: resources(&r),
            };
            let pod_dir = r.store.pod_dir(&id(&r));
            let report = status::look(&pod_dir, || Ok(Some(recorded())), |_| None);
            let health = serde_json::to_value(report.unwrap().unwrap().health).unwrap();
            let path = up::quote(&r.linked);
            let steps = format!("end process {}, then run `branchpod up {path}`", sup.pid);
            let hint = health["hint"].as_str().unwrap();
            assert!(hint.ends_with(&steps), "{hint}");
            proc::kill(sup).unwrap();
            assert!(proc::wait_gone(sup, Duration::from_secs(10)));
            if !survives {
                end([web, web]);
            }
            let (again, _reaper) = up(&r, &config);
            assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
            assert!(!proc::is_running(web), "two of them");
            assert!(proc::is_running(process(&r, "web")));
            assert_eq!(fs::read_to_string(r.linked.join(".env")).unwrap(), "edited");
            down(&r);
        }
    }

    /// Found only once the commands were started: no `down` is advised then either.
    #[cfg(unix)]
    #[test]
    fn a_supervisor_that_hangs_after_the_commands_is_to_be_ended_too() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        let sup = process(&r, "supervisor");
        let hook = r.linked.join("hook");
        fs::write(&hook, format!("kill -STOP {}; sleep 1\n", sup.pid)).unwrap();
        let failure = Failure::of_up(&run(&r, &config).unwrap_err(), &r.linked);
        let hint = failure.hint.unwrap();
        assert!(failure.message.contains("is not up again: "), "{hint}");
        let end = format!("end process {}\n", sup.pid);
        assert!(hint.contains(&end), "{hint}");
        for text in [&failure.message, &hint] {
            assert!(!text.contains("branchpod down"), "{text}");
        }
        fs::remove_file(hook).unwrap();
        proc::kill(sup).unwrap();
        assert!(proc::wait_gone(sup, Duration::from_secs(10)));
        let (again, _reaper) = up(&r, &config);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
        down(&r);
    }

    /// `start` of a command may take long.
    #[cfg(unix)]
    #[test]
    fn a_service_that_ends_while_commands_are_started_is_started_again() {
        let r = setup();
        let config = config(&["web"]);
        let (first, _reaper) = up(&r, &config);
        first.unwrap();
        wait_for_service(&r, "web");
        let web = process(&r, "web");
        // A moment for the supervisor to notice.
        let hook = format!("kill -9 {}; sleep 1\n", web.pid);
        fs::write(r.linked.join("hook"), hook).unwrap();
        let (again, _reaper) = up(&r, &config);
        assert_eq!(again.unwrap().report.outcome, Outcome::Restarted);
        assert!(process(&r, "web") != web && proc::is_running(process(&r, "web")));
        down(&r);
    }

    #[test]
    fn a_command_without_start_is_left_alone_and_said_so() {
        let r = setup();
        let start = format!("start = {}\n", toml(&note()));
        let text = config(&[]).replace(&start, "") + "[[command]]\nname = 'value'\ncreate = ";
        let text = text + &echo("v") + "\n";
        run(&r, &text).unwrap();
        let report = run(&r, &text).unwrap();
        let items: Vec<_> = report
            .items
            .iter()
            .filter(|i| i.kind == Kind::Command)
            .map(|i| (i.name.as_str(), i.detail.as_str()))
            .collect();
        assert_eq!(items, [("app", "left as it is (no `start`)")]);
        assert!(report.report.warnings.is_empty());
    }
}
