//! `bp down`: tears down everything recorded for a pod.
//!
//! Driven by the ledger alone, so it works with the worktree already gone, from another branch, or
//! after the config changed. Every resource that is not destroyed is visited, pending and failed
//! ones included (they may exist partially). Each step is idempotent and its outcome is recorded;
//! a failure does not stop the others, and what is left is reported at the end. Once nothing is
//! left, the pod's state is removed as well, except for the ledger, which is moved to the history.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::files::{self, EntryType};
use crate::ledger::{Event, Kind, Ledger, ResourceState, Status};
use crate::mark::{self, Mark};
use crate::pod::{PodMeta, Store, Unfinished};
use crate::supervisor::{self, Request};
use crate::{commands, control, ports, proc, services};

/// How long a supervisor whose channel broke gets to be gone.
pub(crate) const DYING_WAIT: Duration = Duration::from_secs(1);

/// Outcome of tearing down one resource.
#[derive(Debug)]
pub(crate) struct Step {
    pub(crate) kind: Kind,
    pub(crate) name: String,
    /// Nothing was done, and the resource does not count as left: a command without `destroy` or whose
    /// `create` made nothing that is known of, or a file that went with its worktree, with another
    /// worktree at the path now.
    pub(crate) nothing_to_undo: bool,
    /// For the user, although the resource is not left.
    pub(crate) notice: Option<&'static str>,
    /// `None` when the resource is gone.
    pub(crate) error: Option<String>,
    /// Left for good: another `bp down` cannot do better.
    pub(crate) stuck: bool,
    pub(crate) needs_gc: bool,
}

impl Step {
    /// The name in `--json`; the text output has spaces in it.
    pub(crate) fn outcome(&self) -> &'static str {
        match (&self.error, self.nothing_to_undo) {
            (Some(_), _) => "left",
            (None, false) => "destroyed",
            (None, true) => "nothing_to_undo",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) steps: Vec<Step>,
    /// Every resource is gone, but the pod's own state could not be removed.
    pub(crate) state_error: Option<String>,
}

impl Report {
    /// Nothing recorded for the pod is left.
    pub(crate) fn is_clean(&self) -> bool {
        self.state_error.is_none() && self.steps.iter().all(|s| s.error.is_none())
    }

    pub(crate) fn leftovers(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| s.error.is_some())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Down,
    /// `gc` saw the root missing under lock. Even if it reappears it is not ours.
    Missing,
}

/// Tears down pod `meta`. The caller holds the pod lock.
///
/// Fails only when teardown cannot start (the ledger cannot be read or opened, access to the supervisor
/// is denied, or it would hit the pod of another home); everything after that is collected in the report.
pub(crate) fn teardown(store: &Store, meta: &PodMeta) -> Result<Report> {
    run(store, meta, Mode::Down)
}

pub(crate) fn teardown_missing(store: &Store, meta: &PodMeta) -> Result<Report> {
    run(store, meta, Mode::Missing)
}

fn run(store: &Store, meta: &PodMeta, mode: Mode) -> Result<Report> {
    let resources = store.resources(&meta.id)?;
    let todo = order(&resources);
    // Services are stopped through the supervisor that runs them.
    let supervisor = resources
        .iter()
        .rfind(|r| r.kind == Kind::Supervisor)
        .and_then(|r| data::<supervisor::Record>(r).ok());
    // Not let through to it, we could not stop the services, and would go on to what they use.
    let supervised = |&i: &usize| matches!(resources[i].kind, Kind::Service | Kind::Supervisor);
    if let Some(supervisor) = &supervisor
        && todo.iter().any(supervised)
        && let Err(e) = supervisor::ask(&meta.id, supervisor, &Request::Status)
        && e.is::<supervisor::Denied>()
    {
        return Err(e);
    }
    let mut steps = Vec::new();
    if !todo.is_empty() {
        // Before anything is touched. The mark is removed last, so a `bp down` that is repeated finds
        // the same.
        let (replaced, _) = mark::before_down(store, meta).map_err(|e| {
            if e.is::<mark::OtherHome>() {
                e
            } else {
                e.context(mark::Unread)
            }
        })?;
        let replaced = replaced && mode == Mode::Down;
        let mut ledger = Ledger::open(&store.ledger_path(&meta.id))?;
        if mode == Mode::Missing {
            ledger.by_gc();
        }
        // For `bp status` only: failing to say so is no reason not to tear down.
        let _ = store.write_meta(&meta.with(Some(Unfinished::Down)));
        for i in todo {
            let r = &resources[i];
            let _step =
                tracing::info_span!("destroy", kind = r.kind.as_str(), name = r.name.as_str())
                    .entered();
            let supervisor = supervisor.as_ref();
            let (undone, mut error, stuck, needs_gc) =
                match destroy(store, meta, r, supervisor, replaced, mode, &mut ledger) {
                    Ok(undone) => (undone, None, false, false),
                    Err(e) => (
                        true,
                        Some(format!("{e:#}")),
                        e.is::<commands::NeverCaptured>(),
                        e.is::<commands::labels::NeedsGc>(),
                    ),
                };
            let event = match &error {
                None => Event::Destroyed,
                Some(e) => Event::Failed {
                    error: e.clone(),
                    data: Value::Null,
                },
            };
            // Unrecorded, a destroyed resource is still live in the ledger: the next `bp down`
            // visits it again, which is harmless because every step is idempotent.
            if let Err(e) = ledger.record(r.kind, &r.name, event) {
                error = Some(match error {
                    None => format!("destroyed, but {e:#}"),
                    Some(prev) => format!("{prev}; {e:#}"),
                });
            }
            let notice = match r.kind {
                Kind::Command if error.is_none() => data::<commands::Record>(r)
                    .ok()
                    .filter(|record| mode == Mode::Down || record.gc.is_none())
                    .and_then(|record| commands::notice(&record)),
                _ => None,
            };
            steps.push(Step {
                kind: r.kind,
                name: r.name.clone(),
                nothing_to_undo: !undone,
                notice,
                error,
                stuck,
                needs_gc,
            });
        }
    }
    let mut report = Report {
        steps,
        state_error: None,
    };
    if report.is_clean() {
        // The mark first: later it would not be known any more. An `up` that did not finish cannot be told
        // from a `down` that did not: one caution too many does no harm.
        let unmark = match (&meta.caution, meta.unfinished) {
            (Some(_), Some(_)) => Mark::leave,
            _ => Mark::remove,
        };
        let mark = meta
            .mark
            .as_ref()
            .filter(|m| mode == Mode::Down || !m.inside(&meta.worktree))
            .map_or(Ok(()), unmark);
        let removed = mark.and_then(|()| store.remove_pod(&meta.id));
        report.state_error = removed.err().map(|e| format!("{e:#}"));
    }
    Ok(report)
}

/// Indices of the resources to visit, in teardown order: the reverse of creation, except that
/// services stop first (Windows keeps the files a process holds locked), followed by the
/// supervisor that ran them, and file links go before anything else is removed, so that no
/// recursive delete can reach into the main checkout through one.
fn order(resources: &[ResourceState]) -> Vec<usize> {
    let mut todo: Vec<usize> = (0..resources.len())
        .rev()
        .filter(|&i| resources[i].status != Status::Destroyed)
        .collect();
    todo.sort_by_key(|&i| phase(&resources[i])); // stable: reverse order within a phase
    todo
}

fn phase(r: &ResourceState) -> u8 {
    match r.kind {
        Kind::Service => 0,
        Kind::Supervisor => 1,
        Kind::File if data::<files::Record>(r).is_ok_and(|f| f.entry == EntryType::Link) => 2,
        _ => 3,
    }
}

/// Returns whether there was something to undo, see [`Step::nothing_to_undo`]. `replaced`: the worktree is
/// another one than the pod was made in.
fn destroy(
    store: &Store,
    meta: &PodMeta,
    r: &ResourceState,
    supervisor: Option<&supervisor::Record>,
    replaced: bool,
    mode: Mode,
    ledger: &mut Ledger,
) -> Result<bool> {
    match r.kind {
        Kind::Service => {
            let record: services::Record = data(r)?;
            stop_service(store, &meta.id, supervisor, &r.name, &record)
                .with_context(|| format!("service {:?}", r.name))?;
        }
        Kind::Supervisor => stop_supervisor(&meta.id, &data(r)?)?,
        Kind::File => {
            let record: files::Record = data(r)?;
            if mode == Mode::Missing {
                return Ok(false);
            }
            if replaced {
                return files::remove_from_another(&record);
            }
            files::remove(&record, |moved| {
                let data = serde_json::to_value(moved)?;
                ledger.record(r.kind, &r.name, Event::Moved { data })
            })?;
        }
        Kind::Port => {
            ports::Registry::new(store.home()).release(&meta.id, &r.name)?;
        }
        Kind::Command => {
            let mut record: commands::Record = data(r)?;
            let cwd = command_cwd(store, meta, mode)?;
            if let Some(plan) = &record.gc {
                plan.validate(&record, &meta.id, &r.name)?;
                if record.create_failed {
                    // For a query plan only NotStarted sets this flag.
                    return Ok(false);
                }
                if mode == Mode::Missing {
                    return commands::labels::collect(
                        &mut record,
                        &meta.id,
                        &r.name,
                        &cwd,
                        |data| ledger.record(r.kind, &r.name, Event::Moved { data }),
                    );
                }
                if plan.needs_gc(&record) {
                    return Err(commands::labels::NeedsGc(
                        "label recovery required; down cannot query labels".into(),
                    )
                    .into());
                }
            }
            return commands::destroy(&record, &cwd)
                .with_context(|| format!("command {:?}", r.name));
        }
        Kind::Git => {
            bail!("teardown of {} resources is not supported yet", r.kind)
        }
    }
    Ok(true)
}

/// Asks the supervisor to stop the service. When it is gone, the service's process tree is
/// stopped by its recorded leader or, for an unconfirmed start, its launch receipt.
pub(crate) fn stop_service(
    _store: &Store,
    pod: &str,
    supervisor: Option<&supervisor::Record>,
    name: &str,
    record: &services::Record,
) -> Result<()> {
    let _stopped_by = if let Some(sup) = supervisor {
        let stop = Request::Stop {
            name: name.to_owned(),
        };
        match supervisor::ask(pod, sup, &stop) {
            Ok(_) => sup.process,
            Err(e) if is_gone(sup, &e) => None,
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    // A lost Start reply or a failed ledger append leaves only the intent. Resume
    // uses this same stop before it can replace that intent with another attempt.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if record.process.is_none()
        && let Some(attempt) = &record.receipt
    {
        // Stop is serialized behind StartGated. A missing socket alone is not
        // a barrier: the writer could still publish the receipt and allow exec.
        if _stopped_by != Some(attempt.supervisor) {
            attempt.require_gone()?;
        }
        proc::receipt::recover(&attempt.path(_store, pod), supervisor::GRACE)?;
    }
    // Also after the supervisor answered: it may not know a process recorded for this pod.
    if let Some(process) = record.process
        && !record.is_of_another_boot()
    {
        #[cfg(target_os = "linux")]
        if let Some(scope) = &record.scope {
            let boot = proc::boot_id().context("cannot identify the current boot")?;
            anyhow::ensure!(
                record.boot.as_ref() == Some(&boot),
                "missing service scope boot identity"
            );
            scope.stop_recorded(process)?;
            return Ok(());
        }
        proc::stop_recorded_tree(process, supervisor::GRACE)?;
    }
    Ok(())
}

/// Whether a request failed with `error` because there is no supervisor any more. The channel of
/// one that is being killed can outlive it for a moment, and then breaks: that counts only if the
/// recorded process is gone, too.
fn is_gone(supervisor: &supervisor::Record, error: &anyhow::Error) -> bool {
    if supervisor::is_unreachable(error) {
        return true;
    }
    // Whoever is not let through may not see its process either.
    if supervisor::is_answer(error) || supervisor::is_denied(error) {
        return false;
    }
    supervisor
        .process
        .is_some_and(|process| proc::wait_gone(process, DYING_WAIT))
}

/// Shuts the supervisor down (it stops whatever still runs) and waits for it to exit; kills it if
/// it does not answer or does not exit.
fn stop_supervisor(pod: &str, record: &supervisor::Record) -> Result<()> {
    let answered = match supervisor::ask(pod, record, &Request::Shutdown) {
        Ok(_) => true,
        Err(e) if is_gone(record, &e) => false,
        Err(e) => return Err(e),
    };
    if let Some(process) = record.process {
        let exited = answered && proc::wait_gone(process, supervisor::EXIT_WAIT);
        if !exited {
            proc::kill(process)?;
            if !proc::wait_gone(process, supervisor::EXIT_WAIT) {
                bail!("supervisor (pid {}) does not exit", process.pid);
            }
        }
    }
    control::remove_stale(&record.endpoint)
}

pub(crate) fn data<T: DeserializeOwned>(r: &ResourceState) -> Result<T> {
    serde_json::from_value(r.data.clone())
        .with_context(|| format!("unreadable ledger data of {} {:?}", r.kind, r.name))
}

/// Commands are undone in the worktree root while it exists, otherwise in the `bp` home. Not the
/// pod's state directory: a daemon started by `destroy` (a sync agent, say) would keep it as its
/// working directory, and on Windows the directory could then never be removed.
fn command_cwd(store: &Store, meta: &PodMeta, mode: Mode) -> Result<PathBuf> {
    if mode == Mode::Down && meta.worktree.is_absolute() && meta.worktree.is_dir() {
        return Ok(meta.worktree.clone());
    }
    Ok(std::path::absolute(store.home())?)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::pod::{self, META_VERSION};
    use crate::test_support::{Reaper, fail, launcher, long_running, wait_for_log};

    struct Setup {
        _tmp: tempfile::TempDir,
        store: Store,
        meta: PodMeta,
        tmp: PathBuf,
    }

    fn setup(worktree_exists: bool) -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let worktree = base.join("wt-\u{e9}t\u{e9}");
        if worktree_exists {
            fs::create_dir(&worktree).unwrap();
        }
        let store = Store::at(base.join("home"));
        let meta = PodMeta {
            v: META_VERSION,
            id: pod::pod_id(&worktree),
            worktree,
            main_checkout: None,
            unfinished: None,
            mark: None,
            config_hash: None,
            plugins: Default::default(),
            caution: None,
        };
        store.write_meta(&meta).unwrap();
        Setup {
            _tmp: tmp,
            store,
            meta,
            tmp: base,
        }
    }

    impl Setup {
        fn teardown(&self) -> Result<Report> {
            teardown(&self.store, &self.meta)
        }

        fn record(&self, kind: Kind, name: &str, events: Vec<Event>) {
            let mut ledger = Ledger::open(&self.store.ledger_path(&self.meta.id)).unwrap();
            for e in events {
                ledger.record(kind, name, e).unwrap();
            }
        }

        fn live(&self, kind: Kind, name: &str, data: Value) {
            self.record(kind, name, vec![Event::intent(), Event::Created { data }]);
        }
    }

    fn file_record(root: &Path, rel: &str, entry: &str) -> Value {
        json!({ "root": root, "path": root.join(rel), "type": entry })
    }

    /// Deletes `file`, using only what every CI runner has.
    fn delete(file: &Path) -> Vec<String> {
        let file = file.to_string_lossy().into_owned();
        if cfg!(windows) {
            vec!["cmd".into(), "/d".into(), "/c".into(), "del".into(), file]
        } else {
            vec!["rm".into(), file]
        }
    }

    #[test]
    fn a_root_recreated_during_gc_is_neither_a_target_nor_the_command_cwd() {
        let s = setup(false);
        let wt = &s.meta.worktree;
        s.live(Kind::File, "copy", file_record(wt, "copy", "file"));
        s.live(
            Kind::Command,
            "app",
            json!({"create": ["x"], "destroy": delete(Path::new("marker"))}),
        );
        fs::write(s.store.home().join("marker"), "ours").unwrap();
        fs::create_dir(wt).unwrap();
        fs::write(wt.join("marker"), "new").unwrap();
        fs::write(wt.join("copy"), "new").unwrap();

        let report = teardown_missing(&s.store, &s.meta).unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(report.steps[1].nothing_to_undo);
        assert!(!s.store.home().join("marker").exists());
        assert!(wt.join("marker").exists());
        assert!(wt.join("copy").exists());
    }

    #[test]
    fn tears_down_every_kind_and_removes_the_pod() {
        let s = setup(true);
        let wt = &s.meta.worktree;
        let registry = ports::Registry::new(s.store.home());
        let port = registry
            .allocate(&s.meta.id, "web", [41000, 41999])
            .unwrap();
        s.live(Kind::Port, "web", json!({ "port": port }));

        fs::write(wt.join(".env"), "A=1").unwrap();
        s.live(Kind::File, ".env", file_record(wt, ".env", "file"));
        fs::create_dir_all(wt.join("vendor/pkg")).unwrap();
        fs::write(wt.join("vendor/pkg/a.txt"), "a").unwrap();
        s.live(Kind::File, "vendor", file_record(wt, "vendor", "dir"));

        let marker = s.tmp.join("container");
        fs::write(&marker, "").unwrap();
        s.live(
            Kind::Command,
            "app",
            json!({ "create": ["x"], "stdout": "abc", "destroy": delete(&marker) }),
        );

        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(
            report
                .steps
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["app", "vendor", ".env", "web"]
        );
        assert!(!marker.exists());
        assert_eq!(fs::read_dir(wt).unwrap().count(), 0);
        assert_eq!(registry.registered(&s.meta.id, "web").unwrap(), None);
        assert!(!s.store.pod_dir(&s.meta.id).exists());
        assert_eq!(s.store.find_by_worktree(wt).unwrap(), None);
    }

    #[test]
    fn failures_are_collected_recorded_and_retried() {
        let s = setup(true);
        let wt = &s.meta.worktree;
        // Pending: interrupted before it was made. Its intent data is enough.
        s.record(
            Kind::File,
            "conf",
            vec![Event::Intent {
                data: file_record(wt, "conf", "dir"),
            }],
        );
        s.live(
            Kind::Command,
            "app",
            json!({ "create": ["x"], "destroy": fail(3, "boom") }),
        );
        s.live(Kind::Service, "vite", json!({ "pid": 1 }));
        s.live(Kind::Port, "web", Value::Null);

        let report = s.teardown().unwrap();
        assert!(!report.is_clean());
        let failed: Vec<&str> = report.leftovers().map(|s| s.name.as_str()).collect();
        assert_eq!(failed, ["vite", "app"]);
        let app = report.steps.iter().find(|s| s.name == "app").unwrap();
        assert!(app.error.as_deref().unwrap().contains("exited"), "{app:?}");

        // Recorded: failed ones keep their data for the next attempt, the rest are destroyed.
        let state = s.store.resources(&s.meta.id).unwrap();
        let status = |name: &str| state.iter().find(|r| r.name == name).unwrap();
        assert_eq!(status("conf").status, Status::Destroyed);
        assert_eq!(status("web").status, Status::Destroyed);
        assert_eq!(status("app").status, Status::Failed);
        assert_eq!(status("app").data["destroy"], json!(fail(3, "boom")));
        let meta = s.store.meta(&s.meta.id).unwrap().unwrap();
        assert_eq!(meta.unfinished, Some(Unfinished::Down));

        // The next run visits only what is left.
        let again = s.teardown().unwrap();
        let names: Vec<&str> = again.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["vite", "app"]);
    }

    #[test]
    fn works_when_the_worktree_is_gone() {
        let s = setup(false);
        let marker = s.tmp.join("volume");
        fs::write(&marker, "").unwrap();
        s.live(
            Kind::Command,
            "volume",
            json!({ "create": ["x"], "destroy": delete(&marker) }),
        );
        s.live(
            Kind::File,
            ".env",
            file_record(&s.meta.worktree, ".env", "file"),
        );
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(!marker.exists());
        assert!(!s.store.pod_dir(&s.meta.id).exists());
    }

    #[test]
    fn an_interrupted_directory_delete_is_finished_from_the_trash() {
        let s = setup(true);
        let wt = &s.meta.worktree;
        let trash = wt.join("vendor.bp-trash-1-2");
        fs::create_dir_all(trash.join("half")).unwrap();
        s.live(Kind::File, "vendor", file_record(wt, "vendor", "dir"));
        let mut moved = file_record(wt, "vendor", "dir");
        moved["trash"] = json!(trash);
        s.record(Kind::File, "vendor", vec![Event::Moved { data: moved }]);
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(!trash.exists());
    }

    /// With what the ledgers of 0.2 have: the fingerprint of other content and, if `down` had begun,
    /// where the file was to be kept. That was interrupted before the move, after it, or between a copy
    /// to another volume and the removal.
    #[test]
    fn an_edited_file_of_an_older_version_is_removed() {
        // At its place, recorded as moved, at its new place.
        let cases = [
            (true, false, false),
            (true, true, false),
            (false, true, true),
            (true, true, true),
        ];
        for (in_place, moving, moved) in cases {
            let s = setup(true);
            let path = s.meta.worktree.join(".env");
            let pod = s.store.home().join("saved").join(&s.meta.id);
            let kept = pod.join("1").join(".env");
            let mut data = file_record(&s.meta.worktree, ".env", "file");
            data["fingerprint"] = json!({ "size": 3, "sha256": "00" });
            s.live(Kind::File, ".env", data.clone());
            if in_place {
                fs::write(&path, "A=2").unwrap();
            }
            if moving {
                data["saved"] = json!([kept]);
                s.record(Kind::File, ".env", vec![Event::Moved { data }]);
            }
            if moved {
                fs::create_dir_all(kept.parent().unwrap()).unwrap();
                fs::write(&kept, "A=2").unwrap();
            }
            let report = s.teardown().unwrap();
            assert!(report.is_clean(), "{report:?}");
            assert!(!path.exists());
            assert!(!s.store.pod_dir(&s.meta.id).exists());
            // What an earlier version kept is the user's.
            assert_eq!(kept.exists(), moved);
        }
    }

    /// Only the report tells them apart: to the ledger both are destroyed.
    #[test]
    fn a_command_without_destroy_has_nothing_to_undo() {
        let s = setup(true);
        let marker = s.tmp.join("container");
        fs::write(&marker, "").unwrap();
        s.live(Kind::Command, "image", json!({ "create": ["x"] }));
        let app = json!({ "create": ["x"], "destroy": delete(&marker) });
        s.live(Kind::Command, "app", app);
        s.live(Kind::Port, "web", Value::Null);
        // Fails, so the ledger stays in place.
        let broken = json!({ "create": ["x"], "destroy": fail(3, "boom") });
        s.live(Kind::Command, "broken", broken);

        let report = s.teardown().unwrap();
        let found: Vec<_> = report
            .steps
            .iter()
            .map(|s| (s.name.as_str(), s.nothing_to_undo, s.error.is_some()))
            .collect();
        assert_eq!(
            found,
            [
                ("broken", false, true),
                ("web", false, false),
                ("app", false, false),
                ("image", true, false),
            ]
        );
        let state = s.store.resources(&s.meta.id).unwrap();
        let image = state.iter().find(|r| r.name == "image").unwrap();
        assert_eq!(image.status, Status::Destroyed);
    }

    /// As 0.2 left them: a `create` that failed, and one that was interrupted.
    #[test]
    fn a_command_whose_output_was_never_recorded_is_left() {
        let s = setup(true);
        let data =
            json!({ "create": ["x"], "destroy_unresolved": ["rm", "{{command.app.stdout}}"] });
        let intent = || Event::Intent { data: data.clone() };
        s.record(Kind::Command, "killed", vec![intent()]);
        s.record(Kind::Command, "failed", vec![intent(), Event::failed("x")]);
        for _ in 0..2 {
            let report = s.teardown().unwrap();
            assert_eq!(report.leftovers().count(), 2);
            for step in &report.steps {
                assert!(step.stuck && step.notice.is_none(), "{step:?}");
            }
        }
    }

    #[test]
    fn an_output_file_whose_creation_was_not_recorded_goes_with_the_pod() {
        let s = setup(true);
        let marker = s.tmp.join("container");
        fs::write(&marker, "").unwrap();
        let outputs = s.store.pod_dir(&s.meta.id).join("outputs");
        // Interrupted at some point after the intent: with the file or before it.
        for (name, destroy) in [("env", delete(&marker)), ("none", vec![])] {
            let file = outputs.join(name);
            let mut data = json!({ "create": ["x"], "file": file });
            if !destroy.is_empty() {
                fs::create_dir_all(&outputs).unwrap();
                fs::write(&file, "TOKEN=s3cr3t").unwrap();
                fs::write(outputs.join("env.tmp"), "TOK").unwrap();
                data["destroy"] = json!(destroy);
            }
            s.record(Kind::Command, name, vec![Event::Intent { data }]);
        }
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.steps.len(), 2);
        assert!(!marker.exists());
        assert!(!s.store.pod_dir(&s.meta.id).exists());
    }

    #[test]
    fn an_empty_or_fully_destroyed_ledger_just_removes_the_pod() {
        let s = setup(true);
        s.live(Kind::Port, "web", Value::Null);
        s.record(Kind::Port, "web", vec![Event::Destroyed]);
        let report = s.teardown().unwrap();
        assert!(report.is_clean() && report.steps.is_empty());
        assert!(!s.store.pod_dir(&s.meta.id).exists());
    }

    #[cfg(target_os = "macos")]
    fn attempt(sup: &supervisor::Record) -> services::Attempt {
        services::Attempt {
            nonce: 42,
            supervisor: sup.process.unwrap(),
            boot: proc::boot_id().unwrap(),
        }
    }

    /// Starts a supervisor running one long service; records both as `bp up` would.
    fn supervised(s: &Setup, run: Vec<String>) -> (supervisor::Record, services::Record, Reaper) {
        let endpoint = control::new_endpoint(&s.meta.id).unwrap();
        let process = launcher()
            .launch(&endpoint, &s.tmp, &s.tmp.join("supervisor.log"))
            .unwrap()
            .process;
        let mut reaper = Reaper(vec![process]);
        let sup = supervisor::Record {
            endpoint,
            process: Some(process),
        };
        let start = supervisor::Start {
            name: "web".into(),
            run,
            cwd: s.meta.worktree.clone(),
            env: Default::default(),
            log: s.tmp.join("web.log"),
        };
        #[cfg(target_os = "macos")]
        let request = Request::StartGated {
            start: start.clone(),
            receipt: attempt(&sup).path(&s.store, &s.meta.id),
        };
        #[cfg(not(target_os = "macos"))]
        let request = Request::Start(start.clone());
        let data = supervisor::request(&sup.endpoint, &request).unwrap();
        let web = services::Record {
            run: start.run,
            cwd: start.cwd,
            log: None,
            process: Some(serde_json::from_value(data).unwrap()),
            boot: proc::boot_id(),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            receipt: None,
            #[cfg(target_os = "linux")]
            scope: None,
        };
        reaper.0.extend(web.process);
        wait_for_log(&start.log, "web");
        s.live(
            Kind::Supervisor,
            "supervisor",
            serde_json::to_value(&sup).unwrap(),
        );
        s.live(Kind::Service, "web", serde_json::to_value(&web).unwrap());
        (sup, web, reaper)
    }

    #[test]
    fn services_are_stopped_through_the_supervisor() {
        let s = setup(true);
        let (sup, web, _reaper) = supervised(&s, long_running("web"));
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(!proc::is_running(web.process.unwrap()));
        assert!(!proc::is_running(sup.process.unwrap()));
        assert!(!s.store.pod_dir(&s.meta.id).exists());
    }

    #[test]
    fn services_are_stopped_when_the_supervisor_is_gone() {
        let s = setup(true);
        let (sup, web, _reaper) = supervised(&s, long_running("web"));
        let sup_process = sup.process.unwrap();
        proc::kill(sup_process).unwrap();
        assert!(proc::wait_gone(sup_process, supervisor::EXIT_WAIT));
        let web_process = web.process.unwrap();
        if cfg!(all(unix, not(target_os = "linux"))) {
            assert!(
                proc::is_running(web_process),
                "a service outlives a killed supervisor"
            );
        }

        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(proc::wait_gone(web_process, Duration::from_secs(5)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_worktree_gc_reopens_the_receipt_under_the_current_home() {
        let mut s = setup(true);
        s.store = Store::at(s.meta.worktree.join("../home"));
        let (sup, mut web, _reaper) = supervised(&s, long_running("web"));
        let pid = web.process.take().unwrap();
        let receipt = attempt(&sup);
        let before = receipt.path(&s.store, &s.meta.id);
        assert!(before.exists());
        web.receipt = Some(receipt);
        let data = serde_json::to_value(web).unwrap();
        s.record(Kind::Service, "web", vec![Event::Intent { data }]);
        let supervisor = sup.process.unwrap();
        proc::kill(supervisor).unwrap();
        assert!(proc::wait_gone(supervisor, supervisor::EXIT_WAIT));
        fs::rename(&s.meta.worktree, s.tmp.join("moved")).unwrap();
        assert!(!before.exists() && proc::is_running(pid));

        let reopened = Store::at(s.tmp.join("home"));
        let Some(crate::gc::Outcome::Done(_, report)) =
            crate::gc::collect(&reopened, &s.meta.id, &mut Default::default(), |_| {}).unwrap()
        else {
            panic!("expected gc")
        };
        assert!(report.is_clean(), "{report:?}");
        assert!(!proc::is_running(pid));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_missing_socket_is_not_a_barrier_to_a_late_receipt() {
        let s = setup(true);
        let (sup, mut web, _reaper) = supervised(&s, long_running("web"));
        let pid = web.process.take().unwrap();
        let receipt = attempt(&sup);
        let path = receipt.path(&s.store, &s.meta.id);
        // Hide the receipt until after the first stop, as if the writer had not
        // published it yet. The supervisor still runs but cannot be contacted.
        let delayed = s.tmp.join("delayed");
        fs::rename(&path, &delayed).unwrap();
        web.receipt = Some(receipt);
        let data = serde_json::to_value(&web).unwrap();
        s.record(Kind::Service, "web", vec![Event::Intent { data }]);
        control::remove_stale(&sup.endpoint).unwrap();
        assert!(stop_service(&s.store, &s.meta.id, None, "web", &web).is_err());
        let report = s.teardown().unwrap();
        assert!(
            report.leftovers().any(|step| step.kind == Kind::Service),
            "{report:?}"
        );
        assert!(!proc::is_running(sup.process.unwrap()) && proc::is_running(pid));

        // Retry with only the service's own intent identifying the original writer.
        fs::rename(delayed, path).unwrap();
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(!proc::is_running(pid));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn lost_start_reply_survives_a_failed_down() {
        let s = setup(true);
        let (sup, mut web, _reaper) = supervised(&s, long_running("web"));
        let pid = web.process.take().unwrap();
        let path = attempt(&sup).path(&s.store, &s.meta.id);
        let receipt = fs::read(&path).unwrap();
        // Recreate what up knows if the supervisor died before answering.
        web.receipt = Some(attempt(&sup));
        web.boot = None;
        let data = serde_json::to_value(web).unwrap();
        s.record(Kind::Service, "web", vec![Event::Intent { data }]);
        let supervisor = sup.process.unwrap();
        proc::kill(supervisor).unwrap();
        assert!(proc::wait_gone(supervisor, supervisor::EXIT_WAIT));

        let mut wrong: Value = serde_json::from_slice(&receipt).unwrap();
        wrong["process"]["start"] = json!(pid.start ^ 1);
        fs::write(&path, wrong.to_string()).unwrap();
        let report = s.teardown().unwrap();
        assert!(!report.is_clean(), "{report:?}");
        assert!(path.exists() && proc::is_running(pid));

        fs::write(path, receipt).unwrap();
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(!proc::is_running(pid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_supervisor_takes_the_leader_and_down_stops_the_remaining_group() {
        let s = setup(true);
        let run = ["sh", "-c", "sleep 300 & echo $! web; wait"].map(String::from);
        let (sup, web, _reaper) = supervised(&s, run.into());
        let log = crate::test_support::read_log(&s.tmp.join("web.log"));
        let pid = log.split_whitespace().next().unwrap().parse().unwrap();
        let child = proc::identify(pid).unwrap();
        let leader = web.process.unwrap();
        // A short-lived spawning thread would already have killed the shell. Neither it nor
        // sleep writes again, so a broken log pipe cannot account for either exit.
        supervisor::request(&sup.endpoint, &Request::Status).unwrap();
        assert!(proc::is_running(leader));
        // SAFETY: both calls only query the child's session and group.
        let ids = unsafe { (libc::getsid(pid as _), libc::getpgid(pid as _)) };
        let group = leader.pid as libc::pid_t;
        assert_eq!(ids, (group, group));

        let supervisor = sup.process.unwrap();
        proc::kill(supervisor).unwrap();
        assert!(proc::wait_gone(supervisor, supervisor::EXIT_WAIT));
        assert!(proc::wait_gone(leader, Duration::from_secs(5)));
        assert!(proc::is_running(child));

        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert!(proc::wait_gone(child, Duration::from_secs(5)));
    }

    /// After a reboot the process group with the recorded id may be anybody's. Within one boot a
    /// group whose leader is gone is what is left of the service.
    #[cfg(unix)]
    #[test]
    fn a_process_group_of_another_boot_is_left_alone() {
        use std::os::unix::process::CommandExt;
        for same_boot in [false, true] {
            let s = setup(true);
            let mut leader = std::process::Command::new("sh")
                .args(["-c", "sleep 300 &"])
                .process_group(0)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let group = leader.id() as libc::pid_t;
            assert!(leader.wait().unwrap().success());
            let boot = if same_boot {
                proc::boot_id().unwrap()
            } else {
                "another".to_owned()
            };
            s.live(
                Kind::Service,
                "web",
                json!({
                    "run": ["x"], "cwd": "/", "boot": boot,
                    "process": { "pid": group, "start": 1 },
                }),
            );
            let report = s.teardown().unwrap();
            // SAFETY: plain system call on a group of ours; whether there was one to kill.
            let left = unsafe { libc::killpg(group, libc::SIGKILL) } == 0;
            assert!(report.is_clean(), "{report:?}");
            assert_eq!(left, !same_boot);
        }
    }

    #[test]
    fn a_supervisor_that_never_reported_is_not_waited_for() {
        let s = setup(true);
        // Interrupted between the intent and the supervisor's answer: nothing listens.
        let intent = supervisor::Record {
            endpoint: control::new_endpoint(&s.meta.id).unwrap(),
            process: None,
        };
        s.record(
            Kind::Supervisor,
            "supervisor",
            vec![Event::Intent {
                data: serde_json::to_value(&intent).unwrap(),
            }],
        );
        let report = s.teardown().unwrap();
        assert!(report.is_clean(), "{report:?}");
    }

    #[test]
    fn unreadable_data_is_a_leftover_not_a_crash() {
        let s = setup(true);
        s.live(Kind::File, ".env", json!({ "nonsense": true }));
        let report = s.teardown().unwrap();
        let err = report.steps[0].error.as_deref().unwrap();
        assert!(err.contains("unreadable ledger data"), "{err}");
    }

    #[test]
    fn order_stops_services_then_removes_links_then_the_rest() {
        let root = Path::new("/wt");
        let r = |kind, name: &str, data: Value, status| ResourceState {
            kind,
            name: name.into(),
            status,
            data,
            error: None,
        };
        let resources = [
            r(Kind::Port, "web", Value::Null, Status::Live),
            r(
                Kind::File,
                "nm",
                file_record(root, "nm", "link"),
                Status::Live,
            ),
            r(
                Kind::File,
                "app",
                file_record(root, "app", "dir"),
                Status::Failed,
            ),
            r(Kind::Command, "db", Value::Null, Status::Pending),
            r(
                Kind::File,
                "vendor",
                file_record(root, "app/v", "link"),
                Status::Live,
            ),
            r(Kind::Service, "vite", Value::Null, Status::Live),
            r(Kind::Port, "old", Value::Null, Status::Destroyed),
        ];
        let names: Vec<&str> = order(&resources)
            .into_iter()
            .map(|i| resources[i].name.as_str())
            .collect();
        assert_eq!(names, ["vite", "vendor", "nm", "db", "app", "web"]);
    }
}
