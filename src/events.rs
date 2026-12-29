//! `bp events`: a line of JSON for each change of the pods in the home, for as long as somebody reads.
//!
//! Nobody sends anything. The watcher looks at what is recorded and at the recorded processes every
//! [`POLL`] and tells how that differs from its last look. So `up`, `down` and `gc` do not know about
//! watchers and never wait for one, and what a killed `bp` or supervisor could not have told is seen all
//! the same. The price: what came and went between two looks is not told.
//!
//! The supervisor is asked only when the process of a service is gone, for the exit status: it serves
//! one request at a time, and `bp down` may be the next one.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use serde::{Serialize, Serializer};

use crate::ledger::{self, Kind, Status, now_ms};
use crate::pod::{PodMeta, Store, Unfinished};
use crate::proc::{self, ProcId};
use crate::report::{Pod, SCHEMA};
use crate::status::{self, Recorded, list::read_consistent};
use crate::supervisor::{self, Exit};
use crate::{down, fsutil, gc, services};

/// How often to look.
const POLL: Duration = Duration::from_millis(250);

/// After so long without a line there is one that says nothing. Only a write tells that the reader is
/// gone, and a watcher that nobody reads must not stay for ever.
const HEARTBEAT: Duration = Duration::from_secs(10);

/// Of a supervisor or a service. The names that `bp status` has too mean the same there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    /// Service: it runs without its supervisor.
    Orphaned,
    Exited,
    /// It does not run, and how it ended is not known.
    Gone,
    /// `bp down` or `bp gc` ended it.
    Stopped,
    /// It is not to be seen, nor is its supervisor to be asked.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Service {
    name: String,
    state: State,
    #[serde(serialize_with = "pid")]
    process: ProcId,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "lossy")]
    log: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit: Option<Exit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exited_at_ms: Option<u64>,
}

impl Service {
    fn is_over(&self) -> bool {
        matches!(self.state, State::Exited | State::Gone | State::Stopped)
    }

    fn with(&self, state: State) -> Service {
        Service {
            state,
            exit: None,
            exited_at_ms: None,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct Supervisor {
    state: State,
    #[serde(serialize_with = "pid")]
    process: ProcId,
}

/// The process as other documents have it: the start token is ours.
fn pid<S: Serializer>(process: &ProcId, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Process {
        pid: u32,
    }
    Process { pid: process.pid }.serialize(serializer)
}

fn lossy<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
    path.as_deref()
        .map(Path::to_string_lossy)
        .serialize(serializer)
}

/// What is told about a pod as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Up,
    /// `bp up` or `bp down` is at work.
    Busy,
    /// One of them ended without finishing.
    Failed,
}

/// A pod at one moment.
#[derive(Debug, Clone, PartialEq)]
struct View {
    meta: PodMeta,
    phase: Phase,
    supervisor: Option<Supervisor>,
    /// Those that were started, in that order.
    services: Vec<Service>,
}

impl View {
    fn pod(&self) -> Pod<'_> {
        Pod::new(&self.meta)
    }

    /// The pod, and which command has not finished.
    fn unfinished_pod(&self) -> Pod<'_> {
        Pod {
            unfinished: self.meta.unfinished,
            ..self.pod()
        }
    }

    fn find(&self, service: &Service) -> Option<&Service> {
        self.services
            .iter()
            .find(|s| s.name == service.name && s.process == service.process)
    }

    fn is_going_down(&self) -> bool {
        self.meta.unfinished == Some(Unfinished::Down)
    }
}

/// One line. Public, as every document of `--json`.
#[derive(Serialize)]
struct Line<'a> {
    schema: u32,
    ts_ms: u64,
    #[serde(flatten)]
    event: Event<'a>,
}

#[derive(Serialize)]
#[serde(tag = "event")]
enum Event<'a> {
    #[serde(rename = "snapshot")]
    Snapshot { pods: Vec<Shown<'a>> },
    #[serde(rename = "pod.up")]
    PodUp { pod: Pod<'a> },
    /// `up` or `down` (`pod.unfinished`) will not finish any more.
    #[serde(rename = "pod.failed")]
    PodFailed { pod: Pod<'a> },
    #[serde(rename = "pod.down")]
    PodDown { pod: Pod<'a> },
    #[serde(rename = "gc.cleaned")]
    GcCleaned { pod: Pod<'a> },
    #[serde(rename = "service.started")]
    ServiceStarted { pod: Pod<'a>, service: Service },
    #[serde(rename = "service.exited")]
    ServiceExited { pod: Pod<'a>, service: Service },
    #[serde(rename = "supervisor.exited")]
    SupervisorExited {
        pod: Pod<'a>,
        supervisor: Supervisor,
        /// Those that it ran until then.
        services: Vec<Service>,
    },
    #[serde(rename = "heartbeat")]
    Heartbeat,
}

#[derive(Serialize)]
struct Shown<'a> {
    pod: Pod<'a>,
    state: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    supervisor: Option<Supervisor>,
    services: &'a [Service],
}

impl<'a> Shown<'a> {
    fn new(view: &'a View) -> Shown<'a> {
        Shown {
            pod: view.unfinished_pod(),
            state: view.phase,
            supervisor: view.supervisor,
            services: &view.services,
        }
    }
}

/// What happened to a pod between two looks at it; `old` is `None` if it was not there.
fn changes<'a>(old: Option<&'a View>, new: &'a View) -> Vec<Event<'a>> {
    let mut events = Vec::new();
    let pod = || new.pod();
    let exited = |service: &Service| Event::ServiceExited {
        pod: new.pod(),
        service: service.clone(),
    };
    let over = if new.is_going_down() {
        State::Stopped
    } else {
        State::Gone
    };
    let running = |s: &&Service| !s.is_over();

    if let Some(old) = old {
        let services = || old.services.iter().filter(running);
        // As it is now; a process that is not recorded any more has been replaced or stopped.
        let now = |s: &Service| new.find(s).cloned().unwrap_or_else(|| s.with(over));
        if let Some(was) = old.supervisor
            && matches!(was.state, State::Running | State::Unknown)
            && over == State::Gone
            && new
                .supervisor
                .is_none_or(|is| is.process != was.process || is.state == State::Gone)
        {
            events.push(Event::SupervisorExited {
                pod: pod(),
                supervisor: Supervisor {
                    state: State::Gone,
                    ..was
                },
                services: services().map(now).collect(),
            });
        }
        events.extend(
            services()
                .map(now)
                .filter(Service::is_over)
                .map(|s| exited(&s)),
        );
    }

    let started: Vec<&Service> = new
        .services
        .iter()
        .filter(|s| old.is_none_or(|old| old.find(s).is_none()))
        .collect();
    events.extend(started.iter().map(|s| Event::ServiceStarted {
        pod: pod(),
        service: s.with(State::Running),
    }));
    if new.phase == Phase::Up && old.is_none_or(|old| old.phase != Phase::Up) {
        events.push(Event::PodUp { pod: pod() });
    }
    // What was started and is over already.
    if let Some(supervisor) = new.supervisor
        && supervisor.state == State::Gone
        && old
            .and_then(|old| old.supervisor)
            .is_none_or(|was| was.process != supervisor.process)
    {
        events.push(Event::SupervisorExited {
            pod: pod(),
            supervisor,
            services: started.iter().map(|&s| s.clone()).collect(),
        });
    }
    events.extend(started.iter().filter(|s| s.is_over()).map(|s| exited(s)));
    if new.phase == Phase::Failed && old.is_none_or(|old| old.phase != Phase::Failed) {
        events.push(Event::PodFailed {
            pod: new.unfinished_pod(),
        });
    }
    events
}

/// The end of a pod that is not there any more.
fn end(old: &View, by_gc: bool) -> Vec<Event<'_>> {
    let running = old.services.iter().filter(|s| !s.is_over());
    let mut events: Vec<Event> = running
        .map(|s| Event::ServiceExited {
            pod: old.pod(),
            service: s.with(State::Stopped),
        })
        .collect();
    let pod = old.pod();
    events.push(if by_gc {
        Event::GcCleaned { pod }
    } else {
        Event::PodDown { pod }
    });
    events
}

/// The supervisor and the services as they are. What is over stays as it was seen to end. `ask` is for
/// the supervisor, and called only if a process is gone and nobody took it down.
fn assess(
    recorded: &Recorded,
    old: Option<&View>,
    alive: impl Fn(ProcId) -> bool,
    ask: impl Fn(Option<&supervisor::Record>) -> status::Supervisor,
) -> (Option<Supervisor>, Vec<Service>) {
    let going_down = recorded.meta.unfinished == Some(Unfinished::Down);
    let record = status::supervisor_record(&recorded.resources);
    let answer = OnceCell::new();
    let answer = || answer.get_or_init(|| ask(record.as_ref()));

    let process = record.as_ref().and_then(|r| r.process);
    let mut supervisor = process.map(|process| {
        let was = old
            .and_then(|old| old.supervisor)
            .filter(|was| was.process == process)
            .map(|was| was.state);
        let state = if alive(process) {
            State::Running
        } else if going_down {
            State::Stopped
        } else if let Some(over @ (State::Gone | State::Unknown)) = was {
            over
        } else {
            match answer() {
                // Its process is hidden from us.
                status::Supervisor::Running(_) | status::Supervisor::Unresponsive { .. } => {
                    State::Running
                }
                status::Supervisor::Denied { .. } if was.is_none() => State::Unknown,
                _ => State::Gone,
            }
        };
        Supervisor { state, process }
    });

    let mut services = Vec::new();
    for resource in &recorded.resources {
        if resource.kind != Kind::Service || resource.status == Status::Destroyed {
            continue;
        }
        let Ok(record) = down::data::<services::Record>(resource) else {
            continue;
        };
        let Some(process) = record.process else {
            continue;
        };
        let service = Service {
            name: resource.name.clone(),
            state: State::Running,
            process,
            log: record.log,
            exit: None,
            exited_at_ms: None,
        };
        let was = old.and_then(|old| old.find(&service));
        services.push(match was {
            Some(was) if was.is_over() => was.clone(),
            _ if alive(process) => {
                let orphaned = was.is_some_and(|was| was.state == State::Orphaned)
                    || !supervisor
                        .is_some_and(|s| matches!(s.state, State::Running | State::Unknown));
                service.with(if orphaned {
                    State::Orphaned
                } else {
                    State::Running
                })
            }
            _ if going_down => service.with(State::Stopped),
            Some(was) if was.state == State::Unknown => was.clone(),
            _ => {
                let runtime = status::service_runtime(resource, answer(), |_| false);
                let state = match runtime.state {
                    status::State::Exited => State::Exited,
                    // Its supervisor has not been told yet, or its process is hidden from us.
                    status::State::Running => State::Running,
                    // One that was to be seen before is gone.
                    status::State::Unknown if was.is_none() => State::Unknown,
                    _ => State::Gone,
                };
                Service {
                    state,
                    exit: runtime.exit,
                    exited_at_ms: runtime.exited_at_ms,
                    ..service
                }
            }
        });
    }
    // Killed since its process was looked at.
    if let Some(supervisor) = &mut supervisor
        && supervisor.state == State::Running
        && process.is_some_and(|p| !alive(p))
        && !going_down
        && matches!(answer(), status::Supervisor::Gone)
    {
        supervisor.state = State::Gone;
        for service in &mut services {
            if service.state == State::Running {
                service.state = State::Orphaned;
            }
        }
    }
    (supervisor, services)
}

/// Tells whether the files of a pod have changed, without reading them: length and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp([Option<(u64, SystemTime)>; 2]);

impl Stamp {
    fn of(store: &Store, id: &str) -> Stamp {
        let of = |path: PathBuf| {
            let meta = fs::symlink_metadata(path).ok()?;
            Some((meta.len(), meta.modified().ok()?))
        };
        Stamp([
            of(store.pod_dir(id).join("pod.json")),
            of(store.ledger_path(id)),
        ])
    }
}

struct Tracked {
    /// Taken before the files were read, so a change in between is seen by the next look.
    stamp: Stamp,
    /// Before that: a teardown of what was read is later.
    looked_ms: u64,
    recorded: Recorded,
    view: View,
}

struct Watcher<'a> {
    store: &'a Store,
    pods: BTreeMap<String, Tracked>,
    /// Pods whose records cannot be read, as they were when that was found out: said once.
    unreadable: BTreeMap<String, Stamp>,
    /// Whether the first look was told.
    started: bool,
}

impl<'a> Watcher<'a> {
    fn new(store: &'a Store) -> Watcher<'a> {
        Watcher {
            store,
            pods: BTreeMap::new(),
            unreadable: BTreeMap::new(),
            started: false,
        }
    }

    /// Looks once at every pod; the lines about what has changed. The first look gives a snapshot.
    fn step(&mut self) -> Result<Vec<String>> {
        let mut ids = fsutil::retry_any(|| gc::ids(self.store))?;
        ids.extend(self.pods.keys().cloned());
        ids.sort();
        ids.dedup();

        let mut lines = Vec::new();
        for id in ids {
            let old = self.pods.remove(&id);
            let new = self.look(&id, old.as_ref());
            if self.started {
                for event in self.compare(&id, old.as_ref(), new.as_ref()) {
                    lines.push(line(event)?);
                }
            }
            if let Some(new) = new {
                self.pods.insert(id, new);
            }
        }
        if !self.started {
            self.started = true;
            let pods = self.pods.values().map(|p| Shown::new(&p.view)).collect();
            lines.push(line(Event::Snapshot { pods })?);
        }
        Ok(lines)
    }

    fn compare<'b>(
        &self,
        id: &str,
        old: Option<&'b Tracked>,
        new: Option<&'b Tracked>,
    ) -> Vec<Event<'b>> {
        match (old, new) {
            (None, None) => Vec::new(),
            (Some(old), None) => {
                let by_gc = torn_down_by_gc(self.store, id, old.looked_ms);
                end(&old.view, by_gc == Some(true))
            }
            (Some(old), Some(new)) if old.recorded.meta.mark != new.recorded.meta.mark => {
                // Another `up`. Without a `down` before it, it goes on with the same pod.
                match torn_down_by_gc(self.store, id, old.looked_ms) {
                    Some(by_gc) => {
                        let mut events = end(&old.view, by_gc);
                        events.extend(changes(None, &new.view));
                        events
                    }
                    None => changes(Some(&old.view), &new.view),
                }
            }
            (old, Some(new)) => changes(old.map(|old| &old.view), &new.view),
        }
    }

    /// The pod as it is now; `None` if there is none.
    fn look(&mut self, id: &str, old: Option<&Tracked>) -> Option<Tracked> {
        loop {
            let looked_ms = now_ms();
            let stamp = Stamp::of(self.store, id);
            let new = self.look_once(id, old, looked_ms, stamp)?;
            // `bp down` says that it is at work before it stops anything. What it began to stop since
            // the files were read has not died by itself.
            let same = old.is_some_and(|old| {
                (old.view.supervisor, &old.view.services)
                    == (new.view.supervisor, &new.view.services)
            });
            if same || Stamp::of(self.store, id) == stamp {
                return Some(new);
            }
        }
    }

    /// One that cannot be read stays what it was, and its processes are still looked at.
    fn look_once(
        &mut self,
        id: &str,
        old: Option<&Tracked>,
        looked_ms: u64,
        stamp: Stamp,
    ) -> Option<Tracked> {
        let known = || old.map(|old| old.recorded.clone());
        let recorded = if old.is_some_and(|old| old.stamp == stamp)
            || self.unreadable.get(id) == Some(&stamp)
        {
            known()?
        } else {
            match fsutil::retry_any(|| self.read(id)) {
                Ok(recorded) => {
                    self.unreadable.remove(id);
                    recorded?
                }
                Err(e) => {
                    crate::cli::notice(format_args!("cannot watch pod {id}: {e:#}"));
                    self.unreadable.insert(id.to_owned(), stamp);
                    known()?
                }
            }
        };
        let view = old.map(|old| &old.view);
        // Every request would be a line of the run log, for as long as the watcher runs.
        let ask = |record: Option<&supervisor::Record>| {
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::new(), || {
                status::observe(record)
            })
        };
        let (supervisor, services) = assess(&recorded, view, proc::is_running, ask);
        let phase = if recorded.meta.unfinished.is_none() {
            Phase::Up
        } else if old.is_some_and(|old| old.stamp == stamp && old.view.phase == Phase::Failed) {
            Phase::Failed
        } else {
            self.unfinished(id, stamp)
        };
        Some(Tracked {
            stamp,
            looked_ms,
            view: View {
                meta: recorded.meta.clone(),
                phase,
                supervisor,
                services,
            },
            recorded,
        })
    }

    fn read(&self, id: &str) -> Result<Option<Recorded>> {
        read_consistent(
            || gc::read_meta(self.store, id),
            || self.store.resources(id),
        )
    }

    /// Whether anybody still works on an unfinished pod. A held lock is not disturbed by the question.
    /// A free one is taken for a moment, but only once: nothing is asked again before the pod changes.
    fn unfinished(&self, id: &str, stamp: Stamp) -> Phase {
        if self.store.is_pod_locked(id) || Stamp::of(self.store, id) != stamp {
            // Or it has just been finished: the next look tells.
            return Phase::Busy;
        }
        Phase::Failed
    }
}

/// How a pod seen at `since` was torn down after that: whether by `bp gc`. `None` if it was not, or
/// nothing had been recorded for it. The first time counts.
fn torn_down_by_gc(store: &Store, id: &str, since: u64) -> Option<bool> {
    let time = |name: &str| -> Option<u64> {
        let rest = name.strip_prefix(id)?.strip_prefix('-')?;
        let rest = rest.strip_suffix(".jsonl")?;
        rest.split('-').next()?.parse().ok()
    };
    let (_, path) = fs::read_dir(store.home().join("history"))
        .ok()?
        .flatten()
        .filter_map(|entry| Some((time(entry.file_name().to_str()?)?, entry.path())))
        .filter(|(at, _)| *at >= since)
        .min()?;
    let entries = fsutil::retry_any(|| ledger::read(&path)).unwrap_or_default();
    Some(entries.last().is_some_and(ledger::Entry::is_by_gc))
}

fn line(event: Event<'_>) -> Result<String> {
    Ok(serde_json::to_string(&Line {
        schema: SCHEMA,
        ts_ms: now_ms(),
        event,
    })?)
}

/// Passes a snapshot and then every change to `write`, without the line ending, until that fails.
pub(crate) fn watch(
    store: &Store,
    mut write: impl FnMut(&str) -> io::Result<()>,
) -> Result<Infallible> {
    let mut watcher = Watcher::new(store);
    let mut written = Instant::now();
    loop {
        let mut lines = watcher.step()?;
        if lines.is_empty() && written.elapsed() >= HEARTBEAT {
            lines.push(line(Event::Heartbeat)?);
        }
        for line in &lines {
            write(line)?;
            written = Instant::now();
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::ledger::{Ledger, ResourceState};
    use crate::podlock::PodLock;
    use crate::supervisor::{Ended, ServiceStatus};

    const S: ProcId = ProcId { pid: 7, start: 1 };
    const P: ProcId = ProcId { pid: 8, start: 1 };
    /// Another process with the same pid.
    const Q: ProcId = ProcId { pid: 8, start: 2 };

    fn meta(unfinished: Option<Unfinished>) -> PodMeta {
        PodMeta {
            v: 1,
            id: "p-1".into(),
            worktree: "/wt".into(),
            main_checkout: None,
            unfinished,
            mark: None,
            config_hash: None,
        }
    }

    fn resource(kind: Kind, name: &str, data: Value) -> ResourceState {
        ResourceState {
            kind,
            name: name.into(),
            status: Status::Live,
            data,
            error: None,
        }
    }

    /// A pod with a supervisor and the service `web`.
    fn recorded(unfinished: Option<Unfinished>, web: ProcId) -> Recorded {
        Recorded {
            meta: meta(unfinished),
            resources: vec![
                resource(
                    Kind::Supervisor,
                    "supervisor",
                    json!({ "endpoint": "x", "process": S }),
                ),
                resource(
                    Kind::Service,
                    "web",
                    json!({ "run": ["x"], "cwd": "/wt", "log": "/log", "process": web }),
                ),
            ],
        }
    }

    fn view(
        recorded: &Recorded,
        old: Option<&View>,
        alive: &[ProcId],
        ask: impl Fn() -> status::Supervisor,
    ) -> View {
        let (supervisor, services) = assess(recorded, old, |p| alive.contains(&p), |_| ask());
        View {
            meta: recorded.meta.clone(),
            phase: match recorded.meta.unfinished {
                None => Phase::Up,
                Some(_) => Phase::Busy,
            },
            supervisor,
            services,
        }
    }

    fn never() -> status::Supervisor {
        panic!("the supervisor must not be asked")
    }

    fn up() -> View {
        view(&recorded(None, P), None, &[S, P], never)
    }

    fn answer(ended: Option<Ended>) -> status::Supervisor {
        status::Supervisor::Running(vec![ServiceStatus {
            name: "web".into(),
            process: P,
            ended,
            exit: None,
        }])
    }

    fn denied() -> status::Supervisor {
        status::Supervisor::Denied { error: "no".into() }
    }

    /// The lines without what is the same in all of them.
    fn told(events: Vec<Event>) -> Vec<Value> {
        events
            .into_iter()
            .map(|event| {
                let text = line(event).unwrap();
                assert!(!text.contains('\n'));
                let mut value: Value = serde_json::from_str(&text).unwrap();
                let object = value.as_object_mut().unwrap();
                assert_eq!(object.remove("schema"), Some(json!(1)));
                assert!(object.remove("ts_ms").unwrap().as_u64().unwrap() > 0);
                if object["pod"] == json!({ "id": "p-1", "worktree": "/wt" }) {
                    object.remove("pod");
                }
                value
            })
            .collect()
    }

    fn web(state: &str) -> Value {
        json!({ "name": "web", "state": state, "process": { "pid": 8 }, "log": "/log" })
    }

    #[test]
    fn a_new_pod_tells_its_services_and_then_that_it_is_up() {
        let up = up();
        assert_eq!(
            told(changes(None, &up)),
            [
                json!({ "event": "service.started", "service": web("running") }),
                json!({ "event": "pod.up" }),
            ]
        );
        // And nothing more.
        let same = view(&recorded(None, P), Some(&up), &[S, P], never);
        assert!(changes(Some(&up), &same).is_empty());
    }

    #[test]
    fn a_pod_in_the_making_is_up_only_once_it_is_finished() {
        let busy = view(&recorded(Some(Unfinished::Up), P), None, &[S, P], never);
        assert_eq!(
            told(changes(None, &busy)),
            [json!({ "event": "service.started", "service": web("running") })]
        );
        assert_eq!(
            told(changes(Some(&busy), &up())),
            [json!({ "event": "pod.up" })]
        );
        let failed = View {
            phase: Phase::Failed,
            ..busy.clone()
        };
        assert_eq!(
            told(changes(Some(&busy), &failed)),
            [json!({
                "event": "pod.failed",
                "pod": { "id": "p-1", "worktree": "/wt", "unfinished": "up" }
            })]
        );
        assert!(changes(Some(&failed), &failed).is_empty());
    }

    #[test]
    fn a_service_exits_once_and_with_the_status_that_its_supervisor_saw() {
        let up = up();
        // Not told to the supervisor yet: neither to us.
        let early = view(&recorded(None, P), Some(&up), &[S], || answer(None));
        assert!(changes(Some(&up), &early).is_empty());

        let ended = Ended {
            exit: Exit::Code(3),
            at_ms: 5,
        };
        let exited = view(&recorded(None, P), Some(&early), &[S], || {
            answer(Some(ended))
        });
        let mut service = web("exited");
        service["exit"] = json!({ "code": 3 });
        service["exited_at_ms"] = json!(5);
        assert_eq!(
            told(changes(Some(&early), &exited)),
            [json!({ "event": "service.exited", "service": service })]
        );
        // Known: nobody is asked again, whatever becomes of the supervisor.
        let same = view(&recorded(None, P), Some(&exited), &[S], never);
        assert!(changes(Some(&exited), &same).is_empty());

        // One that is over by the time it is seen for the first time was started all the same.
        let events: Vec<Value> = told(changes(None, &exited))
            .iter()
            .map(|e| e["event"].clone())
            .collect();
        assert_eq!(events, ["service.started", "pod.up", "service.exited"]);
    }

    #[test]
    fn a_killed_supervisor_is_told_with_its_services() {
        let up = up();
        let gone = || status::Supervisor::Gone;
        let supervisor = json!({ "state": "gone", "process": { "pid": 7 } });

        // The service went with it.
        let both = view(&recorded(None, P), Some(&up), &[], gone);
        assert_eq!(
            told(changes(Some(&up), &both)),
            [
                json!({
                    "event": "supervisor.exited",
                    "supervisor": supervisor,
                    "services": [web("gone")]
                }),
                json!({ "event": "service.exited", "service": web("gone") }),
            ]
        );

        // It outlives its supervisor, for a while.
        let orphaned = view(&recorded(None, P), Some(&up), &[P], gone);
        assert_eq!(
            told(changes(Some(&up), &orphaned)),
            [json!({
                "event": "supervisor.exited",
                "supervisor": supervisor,
                "services": [web("orphaned")]
            })]
        );
        let later = view(&recorded(None, P), Some(&orphaned), &[], gone);
        assert_eq!(
            told(changes(Some(&orphaned), &later)),
            [json!({ "event": "service.exited", "service": web("gone") })]
        );
    }

    #[test]
    fn a_supervisor_killed_during_the_look_is_not_missed() {
        let up = up();
        let looks = std::cell::Cell::new(0);
        let alive = |p: ProcId| {
            // There when it is looked for first.
            p == S && looks.replace(looks.get() + 1) == 0
        };
        let (supervisor, services) = assess(&recorded(None, P), Some(&up), alive, |_| {
            status::Supervisor::Gone
        });
        assert_eq!(supervisor.unwrap().state, State::Gone);
        assert_eq!(services[0].state, State::Gone);
    }

    #[test]
    fn another_up_replaces_what_was_over() {
        let up = up();
        let gone = || status::Supervisor::Gone;
        let dead = view(&recorded(None, P), Some(&up), &[], gone);
        let again = view(&recorded(None, Q), Some(&dead), &[S, Q], never);
        assert_eq!(
            told(changes(Some(&dead), &again)),
            [json!({ "event": "service.started", "service": web("running") })]
        );
        // The end of the first was not seen, but it is over.
        assert_eq!(
            told(changes(Some(&up), &again)),
            [
                json!({ "event": "service.exited", "service": web("gone") }),
                json!({ "event": "service.started", "service": web("running") }),
            ]
        );
    }

    #[test]
    fn what_down_ends_is_stopped_and_no_supervisor_is_missed() {
        let up = up();
        let down = view(&recorded(Some(Unfinished::Down), P), Some(&up), &[], never);
        assert_eq!(
            told(changes(Some(&up), &down)),
            [json!({ "event": "service.exited", "service": web("stopped") })]
        );
        assert_eq!(told(end(&down, false)), [json!({ "event": "pod.down" })]);
        // Too fast to be seen at work.
        assert_eq!(
            told(end(&up, true)),
            [
                json!({ "event": "service.exited", "service": web("stopped") }),
                json!({ "event": "gc.cleaned" }),
            ]
        );
    }

    #[test]
    fn what_cannot_be_seen_is_unknown_until_it_was_seen() {
        let hidden = view(&recorded(None, P), None, &[], denied);
        assert_eq!(hidden.supervisor.unwrap().state, State::Unknown);
        assert_eq!(hidden.services[0].state, State::Unknown);
        // Nobody is asked again, and nothing is told.
        let same = view(&recorded(None, P), Some(&hidden), &[], never);
        assert!(changes(Some(&hidden), &same).is_empty());

        // One that was seen before has gone.
        let up = up();
        let gone = view(&recorded(None, P), Some(&up), &[], denied);
        assert_eq!(gone.supervisor.unwrap().state, State::Gone);
        assert_eq!(gone.services[0].state, State::Gone);
    }

    /// A home for one pod.
    struct Home {
        _tmp: tempfile::TempDir,
        store: Store,
        meta: PodMeta,
    }

    impl Home {
        fn new() -> Home {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::at(tmp.path().to_path_buf());
            let worktree = tmp.path().join("wt");
            let meta = PodMeta {
                id: crate::pod::pod_id(&worktree),
                worktree,
                ..meta(None)
            };
            Home {
                _tmp: tmp,
                store,
                meta,
            }
        }

        fn lock(&self) -> PodLock {
            self.store.lock_pod(&self.meta.id, "test", |_| ()).unwrap()
        }

        fn write(&self, unfinished: Option<Unfinished>) {
            self.store.write_meta(&self.meta.with(unfinished)).unwrap();
        }

        fn record(&self, by_gc: bool) {
            let mut ledger = Ledger::open(&self.store.ledger_path(&self.meta.id)).unwrap();
            if by_gc {
                ledger.by_gc();
            }
            ledger
                .record(Kind::Port, "web", ledger::Event::Destroyed)
                .unwrap();
        }
    }

    fn events(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                value["event"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    #[test]
    fn the_first_look_is_a_snapshot_also_of_nothing() {
        let home = Home::new();
        let mut watcher = Watcher::new(&home.store);
        let lines = watcher.step().unwrap();
        let value: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(events(&lines), ["snapshot"]);
        assert_eq!(value["pods"], json!([]));

        home.write(None);
        assert_eq!(events(&watcher.step().unwrap()), ["pod.up"]);
        let lines = Watcher::new(&home.store).step().unwrap();
        let value: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(
            value["pods"],
            json!([{
                "pod": { "id": home.meta.id, "worktree": home.meta.worktree },
                "state": "up",
                "services": []
            }])
        );
        assert!(watcher.step().unwrap().is_empty());
    }

    #[test]
    fn an_unfinished_pod_fails_when_nobody_works_on_it_any_more() {
        let home = Home::new();
        let mut watcher = Watcher::new(&home.store);
        watcher.step().unwrap();
        let lock = home.lock();
        home.write(Some(Unfinished::Up));
        assert!(watcher.step().unwrap().is_empty());
        drop(lock);
        assert_eq!(events(&watcher.step().unwrap()), ["pod.failed"]);
        assert!(watcher.step().unwrap().is_empty());
    }

    #[test]
    fn who_tore_a_pod_down_is_in_its_history() {
        for (by_gc, event) in [(true, "gc.cleaned"), (false, "pod.down")] {
            let home = Home::new();
            home.write(None);
            let mut watcher = Watcher::new(&home.store);
            watcher.step().unwrap();
            let _lock = home.lock();
            home.record(by_gc);
            home.store.remove_pod(&home.meta.id).unwrap();
            assert_eq!(events(&watcher.step().unwrap()), [event]);
            assert!(watcher.step().unwrap().is_empty());
        }
    }

    #[test]
    fn what_cannot_be_read_stays_what_it_was() {
        let home = Home::new();
        home.write(None);
        let mut watcher = Watcher::new(&home.store);
        watcher.step().unwrap();
        let path = home.store.pod_dir(&home.meta.id).join("pod.json");
        fs::write(&path, "damaged").unwrap();
        assert!(watcher.step().unwrap().is_empty());
        assert!(watcher.step().unwrap().is_empty());
        assert_eq!(watcher.pods.len(), 1);
        // Never seen in a better state.
        let lines = Watcher::new(&home.store).step().unwrap();
        let value: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["pods"], json!([]));

        home.write(Some(Unfinished::Down));
        assert_eq!(events(&watcher.step().unwrap()), ["pod.failed"]);
    }

    #[test]
    fn a_failed_write_ends_it() {
        let home = Home::new();
        let mut written = Vec::new();
        let Err(error) = watch(&home.store, |line| {
            written.push(line.to_owned());
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let error = error.downcast::<io::Error>().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(events(&written), ["snapshot"]);
    }
}
