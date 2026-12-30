//! `bp events`: a line of JSON for each change of the pods in the home, for as long as somebody reads.
//!
//! Nobody sends anything. The watcher looks at what is recorded and at the recorded processes every
//! [`POLL`] and tells how that differs from its last look. So `up`, `down` and `gc` do not know about
//! watchers and never wait for one, and what a killed `bp` or supervisor could not have told is seen all
//! the same. The price: what came and went between two looks is not told.
//!
//! The supervisor is asked only when the process of a service is gone, for the exit status: it serves
//! one request at a time, and `bp down` may be the next one.
//!
//! What `up`, `down` and `gc` tell plugins ([`crate::plugins`]) is found out in the same way, from a look
//! before and one after ([`Held`]). That needs no watcher.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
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

/// How often to try again to read a pod that cannot be read. Its files need not change for that: a
/// virus scanner may have held them, or a network drive was away.
const REREAD: Duration = Duration::from_secs(2);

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
    // What is not recorded any more. `up` replaces nothing in a pod that a `down` did not finish.
    let over = if new.is_going_down() {
        State::Stopped
    } else {
        State::Gone
    };
    let running = |s: &&Service| !s.is_over();

    if let Some(old) = old {
        let services = || old.services.iter().filter(running);
        // As it is now.
        let now = |s: &Service| new.find(s).cloned().unwrap_or_else(|| s.with(over));
        if let Some(was) = old.supervisor
            && matches!(was.state, State::Running | State::Unknown)
            && State::Gone
                == new
                    .supervisor
                    .filter(|is| is.process == was.process)
                    .map_or(over, |is| is.state)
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

/// The supervisor and the services as they are. What is over stays as it was seen to end. `going_down`:
/// what does not run was stopped by `down` or `gc`. `ask` is for the supervisor, and called only if a
/// process is gone and nobody took it down.
fn assess(
    recorded: &Recorded,
    old: Option<&View>,
    going_down: bool,
    alive: impl Fn(ProcId) -> bool,
    ask: impl Fn(Option<&supervisor::Record>) -> status::Supervisor,
) -> (Option<Supervisor>, Vec<Service>) {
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
        } else if let Some(over @ (State::Gone | State::Stopped | State::Unknown)) = was {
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

    /// Whether anything is recorded in it, so that a teardown leaves it in the history.
    fn has_ledger(&self) -> bool {
        self.0[1].is_some_and(|(len, _)| len > 0)
    }
}

/// A ledger in the history: when it was moved there, the number that tells it from others of the same
/// time, and where it is.
type Past = (u64, u64, PathBuf);

/// Records that cannot be read.
struct Unreadable {
    stamp: Stamp,
    tried: Instant,
}

/// What reading the records of a pod gave.
enum Records {
    /// There is no such pod.
    Gone,
    /// They have not changed, or cannot be read: what is known has to do.
    Kept,
    Read(Box<Recorded>, Vec<Past>),
}

struct Tracked {
    /// Of the files that were read, taken before that: a change in between is seen by the next look.
    stamp: Stamp,
    /// Teardowns of earlier pods with this id. Any other in the history is that of this one. Not told by
    /// time: that in the name of the file is from before the ledger is moved, and clocks are set.
    past: Vec<Past>,
    recorded: Recorded,
    view: View,
}

impl Tracked {
    /// Whether `meta` is of the same pod, not of one that was made after a `down`.
    fn is(&self, meta: &PodMeta) -> bool {
        self.recorded.meta.mark == meta.mark
    }
}

struct Watcher<'a> {
    store: &'a Store,
    alive: Box<dyn Fn(ProcId) -> bool + 'a>,
    reread: Duration,
    pods: BTreeMap<String, Tracked>,
    /// As they were when that was found out: said once.
    unreadable: BTreeMap<String, Unreadable>,
    /// Whether the home has been there. It is made by the first `bp up`.
    found: bool,
    /// Whether the first look was told.
    started: bool,
}

impl<'a> Watcher<'a> {
    fn new(store: &'a Store) -> Watcher<'a> {
        Watcher {
            store,
            alive: Box::new(proc::is_running),
            reread: REREAD,
            pods: BTreeMap::new(),
            unreadable: BTreeMap::new(),
            found: false,
            started: false,
        }
    }

    /// Looks once at every pod; the lines about what has changed. The first look gives a snapshot.
    fn step(&mut self) -> Result<Vec<String>> {
        let mut ids = fsutil::retry_any(|| {
            let ids = gc::ids(self.store)?;
            let there = self.is_home_there()?;
            ensure!(
                there || !self.found,
                "{} is not there any more",
                self.store.home().join("pods").display()
            );
            self.found = there;
            anyhow::Ok(ids)
        })?;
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

    fn is_home_there(&self) -> Result<bool> {
        Ok(gc::metadata(&self.store.home().join("pods"))?.is_some())
    }

    fn compare<'b>(
        &self,
        id: &str,
        old: Option<&'b Tracked>,
        new: Option<&'b Tracked>,
    ) -> Vec<Event<'b>> {
        match (old, new) {
            (None, None) => Vec::new(),
            (Some(old), None) => end(&old.view, self.torn_down_by_gc(id, old) == Some(true)),
            (Some(old), Some(new)) if !old.is(&new.recorded.meta) => {
                // Another `up`. Without a `down` before it, it goes on with the same pod.
                match self.torn_down_by_gc(id, old) {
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

    /// The pod as it is now; `None` if there is none. One that cannot be read stays what it was, and its
    /// processes are still looked at.
    fn look(&mut self, id: &str, old: Option<&Tracked>) -> Option<Tracked> {
        loop {
            let stamp = Stamp::of(self.store, id);
            let new = match self.records(id, old, stamp) {
                Records::Gone => return None,
                Records::Kept => {
                    let old = old?;
                    let phase = match old.view.phase {
                        Phase::Busy if old.stamp == stamp => self.unfinished(id, stamp),
                        phase => phase,
                    };
                    let (recorded, past) = (old.recorded.clone(), old.past.clone());
                    self.assessed(Some(old), old.stamp, phase, recorded, past)
                }
                Records::Read(recorded, past) => {
                    let phase = match recorded.meta.unfinished {
                        None => Phase::Up,
                        Some(_) => self.unfinished(id, stamp),
                    };
                    self.assessed(old, stamp, phase, *recorded, past)
                }
            };
            // `bp down` says that it is at work before it stops anything. What it began to stop since
            // the files were read has not died by itself. And what the history has of a pod that is
            // still there is of earlier ones.
            let same = old.is_some_and(|old| {
                old.is(&new.recorded.meta)
                    && (old.view.supervisor, &old.view.services)
                        == (new.view.supervisor, &new.view.services)
            });
            if same || Stamp::of(self.store, id) == stamp {
                return Some(new);
            }
        }
    }

    fn assessed(
        &self,
        old: Option<&Tracked>,
        stamp: Stamp,
        phase: Phase,
        recorded: Recorded,
        past: Vec<Past>,
    ) -> Tracked {
        // Once `down` has failed, nobody stops anything any more. What was gone when that was seen first
        // was still its work.
        let going_down = recorded.meta.unfinished == Some(Unfinished::Down)
            && (phase == Phase::Busy || old.is_some_and(|old| old.view.phase != Phase::Failed));
        // Every request would be a line of the run log, for as long as the watcher runs.
        let ask = |record: Option<&supervisor::Record>| {
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::new(), || {
                status::observe(record)
            })
        };
        let view = old.map(|old| &old.view);
        let (supervisor, services) = assess(&recorded, view, going_down, &self.alive, ask);
        Tracked {
            stamp,
            past,
            view: View {
                meta: recorded.meta.clone(),
                phase,
                supervisor,
                services,
            },
            recorded,
        }
    }

    fn records(&mut self, id: &str, old: Option<&Tracked>, stamp: Stamp) -> Records {
        let failed = self.unreadable.get(id).filter(|u| u.stamp == stamp);
        let result = match failed {
            Some(failed) if failed.tried.elapsed() < self.reread => return Records::Kept,
            // Not several times in a row: that holds up the news of other pods.
            Some(_) => self.read(id, old),
            None if old.is_some_and(|old| old.stamp == stamp) => return Records::Kept,
            None => fsutil::retry_any(|| self.read(id, old)),
        };
        match result {
            Ok(records) => {
                self.unreadable.remove(id);
                records
            }
            Err(e) => {
                if failed.is_none() {
                    crate::cli::notice(format_args!("cannot watch pod {id}: {e:#}"));
                }
                let tried = Instant::now();
                self.unreadable
                    .insert(id.to_owned(), Unreadable { stamp, tried });
                Records::Kept
            }
        }
    }

    fn read(&self, id: &str, old: Option<&Tracked>) -> Result<Records> {
        let recorded = read_consistent(
            || gc::read_meta(self.store, id),
            || self.store.resources(id),
        )?;
        let Some(recorded) = recorded else {
            // A teardown moves the ledger to the history and removes `pod.json` after that. If it is
            // missing otherwise, the pod is not gone, only what is known of it.
            let ledger = gc::metadata(&self.store.ledger_path(id))?;
            ensure!(
                ledger.is_none_or(|l| l.len() == 0),
                "ledger without pod.json"
            );
            ensure!(self.is_home_there()?, "the home is not there");
            if let Some(old) = old
                && old.stamp.has_ledger()
            {
                self.teardown(id, old)?
                    .context("its records are gone, but it was not taken down")?;
            }
            return Ok(Records::Gone);
        };
        let past = match old {
            Some(old) if old.is(&recorded.meta) => old.past.clone(),
            _ => {
                let mut past = self.history(id)?;
                // A teardown that has moved the ledger already and is about to remove the rest.
                if recorded.meta.unfinished == Some(Unfinished::Down)
                    && !Stamp::of(self.store, id).has_ledger()
                {
                    past.pop();
                }
                past
            }
        };
        Ok(Records::Read(Box::new(recorded), past))
    }

    /// The ledgers of the pods with this id that were torn down, the oldest first.
    fn history(&self, id: &str) -> Result<Vec<Past>> {
        let past = |path: PathBuf| -> Option<Past> {
            let name = path.file_name()?.to_str()?;
            let name = name.strip_prefix(id)?.strip_prefix('-')?;
            let name = name.strip_suffix(".jsonl")?;
            let (time, number) = name.split_once('-').unwrap_or((name, "0"));
            Some((time.parse().ok()?, number.parse().ok()?, path))
        };
        let dir = self.store.home().join("history");
        let cannot = || format!("cannot read {}", dir.display());
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(cannot),
        };
        let mut history = Vec::new();
        for entry in entries {
            history.extend(past(entry.with_context(cannot)?.path()));
        }
        history.sort();
        Ok(history)
    }

    /// The ledger that the teardown of this very pod left.
    fn teardown(&self, id: &str, pod: &Tracked) -> Result<Option<PathBuf>> {
        let mut history = self.history(id)?.into_iter();
        let own = history.find(|past| !pod.past.contains(past));
        Ok(own.map(|(_, _, path)| path))
    }

    /// Whether `bp gc` tore this pod down. `None` if nobody did, or nothing was recorded for it.
    fn torn_down_by_gc(&self, id: &str, pod: &Tracked) -> Option<bool> {
        let path = fsutil::retry_any(|| self.teardown(id, pod)).ok()??;
        let entries = fsutil::retry_any(|| ledger::read(&path)).unwrap_or_default();
        Some(entries.last().is_some_and(ledger::Entry::is_by_gc))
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

/// A pod as the command that holds its lock finds it.
pub(crate) struct Held {
    stamp: Stamp,
    view: Option<View>,
}

/// What a command did to a pod.
#[derive(Default)]
pub(crate) struct Told {
    /// As `bp events` has them.
    pub(crate) lines: Vec<String>,
    /// The worktree and the main checkout, if anything is told.
    pub(crate) checkouts: Vec<PathBuf>,
}

impl Held {
    /// Before the command does anything. If somebody else has left the pod unfinished, it goes on with it.
    pub(crate) fn look(store: &Store, id: &str) -> Result<Held> {
        let stamp = Stamp::of(store, id);
        // How a service ended that does not run any more is not told, so nobody is asked: a supervisor
        // that hangs would hold up each command, and `gc` once for every pod.
        let view = Held::view(store, id, None, Phase::Busy, |_| status::Supervisor::Gone)?;
        Ok(Held { stamp, view })
    }

    /// Once it is done, with the lock still held. A command that refused has changed nothing, and nothing
    /// is told of what happened to the pod without it.
    pub(crate) fn told(&self, store: &Store, id: &str, by_gc: bool) -> Result<Told> {
        if Stamp::of(store, id) == self.stamp {
            return Ok(Told::default());
        }
        let new = Held::view(
            store,
            id,
            self.view.as_ref(),
            Phase::Failed,
            status::observe,
        )?;
        let Some(meta) = new.as_ref().or(self.view.as_ref()).map(|view| &view.meta) else {
            return Ok(Told::default());
        };
        let events = match (&self.view, &new) {
            (Some(old), None) => end(old, by_gc),
            (old, Some(new)) => changes(old.as_ref(), new),
            (None, None) => Vec::new(),
        };
        let checkouts = std::iter::once(&meta.worktree).chain(&meta.main_checkout);
        Ok(Told {
            lines: events.into_iter().map(line).collect::<Result<_>>()?,
            checkouts: checkouts.cloned().collect(),
        })
    }

    fn view(
        store: &Store,
        id: &str,
        old: Option<&View>,
        unfinished: Phase,
        ask: impl Fn(Option<&supervisor::Record>) -> status::Supervisor,
    ) -> Result<Option<View>> {
        let recorded = read_consistent(|| gc::read_meta(store, id), || store.resources(id))?;
        Ok(recorded.map(|recorded| {
            let going_down = recorded.meta.unfinished == Some(Unfinished::Down);
            let (supervisor, services) = assess(&recorded, old, going_down, proc::is_running, ask);
            View {
                phase: match recorded.meta.unfinished {
                    None => Phase::Up,
                    Some(_) => unfinished,
                },
                supervisor,
                services,
                meta: recorded.meta,
            }
        }))
    }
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
    use std::cell::{Cell, RefCell};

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
            plugins: BTreeMap::new(),
            caution: None,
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
        let going_down = recorded.meta.unfinished == Some(Unfinished::Down);
        let alive = |p| alive.contains(&p);
        let (supervisor, services) = assess(recorded, old, going_down, alive, |_| ask());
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
        let (supervisor, services) = assess(&recorded(None, P), Some(&up), false, alive, |_| {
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

    /// A home for one pod, with a supervisor and the service `web`. Nothing of it runs.
    struct Home {
        _tmp: tempfile::TempDir,
        store: Store,
        worktree: PathBuf,
        id: String,
        ups: Cell<usize>,
        /// Those that count as running.
        alive: RefCell<Vec<ProcId>>,
    }

    impl Home {
        fn new() -> Home {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::at(tmp.path().join("home"));
            let worktree = tmp.path().join("wt");
            Home {
                _tmp: tmp,
                store,
                id: crate::pod::pod_id(&worktree),
                worktree,
                ups: Cell::new(0),
                alive: RefCell::new(vec![S, P]),
            }
        }

        fn meta(&self) -> PodMeta {
            // Of another length after each `up`: the files of two pods must not look the same.
            let mark = json!({ "path": "mark", "id": "x".repeat(self.ups.get()) });
            PodMeta {
                id: self.id.clone(),
                worktree: self.worktree.clone(),
                mark: Some(serde_json::from_value(mark).unwrap()),
                ..meta(None)
            }
        }

        /// The first look is over.
        fn watcher(&self) -> Watcher<'_> {
            let mut watcher = self.new_watcher();
            assert_eq!(events(&watcher.step().unwrap()), ["snapshot"]);
            watcher
        }

        fn new_watcher(&self) -> Watcher<'_> {
            Watcher {
                alive: Box::new(|p| self.alive.borrow().contains(&p)),
                reread: Duration::ZERO,
                ..Watcher::new(&self.store)
            }
        }

        fn lock(&self) -> PodLock {
            self.store.lock_pod(&self.id, "test", |_| ()).unwrap()
        }

        fn write(&self, unfinished: Option<Unfinished>) {
            self.store
                .write_meta(&self.meta().with(unfinished))
                .unwrap();
        }

        /// What `up` leaves.
        fn up(&self) {
            self.ups.set(self.ups.get() + 1);
            self.write(None);
            let mut ledger = self.ledger();
            for r in recorded(None, P).resources {
                let created = ledger::Event::Created { data: r.data };
                ledger.record(r.kind, &r.name, created).unwrap();
            }
        }

        fn ledger(&self) -> Ledger {
            Ledger::open(&self.store.ledger_path(&self.id)).unwrap()
        }

        /// `down` or `gc`, but for the removal of the records.
        fn tear_down(&self, by_gc: bool) {
            self.write(Some(Unfinished::Down));
            let mut ledger = self.ledger();
            if by_gc {
                ledger.by_gc();
            }
            for (kind, name) in [(Kind::Service, "web"), (Kind::Supervisor, "supervisor")] {
                ledger.record(kind, name, ledger::Event::Destroyed).unwrap();
            }
        }

        fn down(&self, by_gc: bool) {
            self.tear_down(by_gc);
            self.store.remove_pod(&self.id).unwrap();
        }

        /// The first half of `Store::remove_pod`, which takes the time before it moves the ledger.
        fn move_ledger(&self) {
            let history = self.store.home().join("history");
            fs::create_dir_all(&history).unwrap();
            let name = format!("{}-{}.jsonl", self.id, now_ms() - 1);
            fs::rename(self.store.ledger_path(&self.id), history.join(name)).unwrap();
        }
    }

    fn events(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                let event = value["event"].as_str().unwrap();
                match value["service"]["state"].as_str() {
                    Some(state) if event == "service.exited" => format!("{event} {state}"),
                    _ => event.to_owned(),
                }
            })
            .collect()
    }

    /// What is told next. Not always at once: on Unix a child that another test forks while a lock is held
    /// keeps it until its `exec`.
    fn next(watcher: &mut Watcher) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let events = events(&watcher.step().unwrap());
            if !events.is_empty() {
                return events;
            }
            assert!(Instant::now() < deadline, "nothing is told");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_quiet(watcher: &mut Watcher) {
        for _ in 0..3 {
            assert_eq!(events(&watcher.step().unwrap()), Vec::<String>::new());
        }
    }

    const STOPPED: &str = "service.exited stopped";
    const UP: [&str; 2] = ["service.started", "pod.up"];

    #[test]
    fn the_first_look_is_a_snapshot_also_of_nothing() {
        let home = Home::new();
        let mut watcher = home.new_watcher();
        let lines = watcher.step().unwrap();
        let value: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(events(&lines), ["snapshot"]);
        assert_eq!(value["pods"], json!([]));

        home.write(None);
        assert_eq!(events(&watcher.step().unwrap()), ["pod.up"]);
        let lines = home.new_watcher().step().unwrap();
        let value: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(
            value["pods"],
            json!([{
                "pod": { "id": home.id, "worktree": home.worktree },
                "state": "up",
                "services": []
            }])
        );
        assert_quiet(&mut watcher);
    }

    #[test]
    fn an_unfinished_pod_fails_when_nobody_works_on_it_any_more() {
        let home = Home::new();
        let mut watcher = home.watcher();
        let lock = home.lock();
        home.write(Some(Unfinished::Up));
        assert_quiet(&mut watcher);
        drop(lock);
        assert_eq!(next(&mut watcher), ["pod.failed"]);
        assert_quiet(&mut watcher);
    }

    #[test]
    fn who_tore_a_pod_down_is_in_its_history() {
        for (by_gc, end) in [(true, "gc.cleaned"), (false, "pod.down")] {
            let home = Home::new();
            // One of the past, by the other one.
            home.up();
            home.down(!by_gc);
            home.up();
            let mut watcher = home.watcher();
            home.down(by_gc);
            assert_eq!(events(&watcher.step().unwrap()), [STOPPED, end]);
            assert_quiet(&mut watcher);
        }
    }

    #[test]
    fn a_pod_made_again_between_two_looks_is_another_one() {
        for (by_gc, end) in [(true, "gc.cleaned"), (false, "pod.down")] {
            let home = Home::new();
            home.up();
            let mut watcher = home.watcher();
            home.down(by_gc);
            home.up();
            let told = events(&watcher.step().unwrap());
            assert_eq!(told, [&[STOPPED, end], &UP[..]].concat());
            assert_quiet(&mut watcher);
            // The first teardown is not that of the second pod.
            home.down(!by_gc);
            let other = if by_gc { "pod.down" } else { "gc.cleaned" };
            assert_eq!(events(&watcher.step().unwrap()), [STOPPED, other]);
        }
    }

    /// The ledger is in the history, and `pod.json` is still there.
    #[test]
    fn a_look_into_the_end_of_a_teardown_loses_nothing() {
        for (by_gc, end) in [(true, "gc.cleaned"), (false, "pod.down")] {
            let home = Home::new();
            home.up();
            home.down(!by_gc);
            home.up();
            let mut first = home.watcher();
            let lock = home.lock();
            home.tear_down(by_gc);
            home.move_ledger();
            assert_eq!(events(&first.step().unwrap()), [STOPPED]);
            // One that starts right now.
            let mut second = home.watcher();
            home.store.remove_pod(&home.id).unwrap();
            drop(lock);
            home.up();
            for watcher in [&mut first, &mut second] {
                let told = events(&watcher.step().unwrap());
                assert_eq!(told, [&[end], &UP[..]].concat());
            }
        }
    }

    /// It says so in `pod.json` before that, but the files were read already.
    #[test]
    fn what_a_down_stops_during_the_look_has_not_crashed() {
        let home = Home::new();
        home.up();
        let _lock = home.lock();
        let written = Cell::new(false);
        let mut watcher = home.watcher();
        watcher.alive = Box::new(|p| {
            if p == P && !written.replace(true) {
                home.write(Some(Unfinished::Down));
            }
            p == S
        });
        assert_eq!(events(&watcher.step().unwrap()), [STOPPED]);
    }

    #[test]
    fn after_a_failed_down_what_ends_has_crashed() {
        let home = Home::new();
        home.up();
        let mut watcher = home.watcher();
        let lock = home.lock();
        home.write(Some(Unfinished::Down));
        assert_quiet(&mut watcher);
        drop(lock);
        assert_eq!(next(&mut watcher), ["pod.failed"]);

        home.alive.replace(vec![P]);
        assert_eq!(events(&watcher.step().unwrap()), ["supervisor.exited"]);
        home.alive.replace(vec![]);
        assert_eq!(events(&watcher.step().unwrap()), ["service.exited gone"]);
        assert_quiet(&mut watcher);
        home.down(false);
        assert_eq!(events(&watcher.step().unwrap()), ["pod.down"]);
    }

    #[test]
    fn what_a_down_that_fails_at_once_has_ended_is_stopped() {
        let home = Home::new();
        home.up();
        let mut watcher = home.watcher();
        home.alive.replace(vec![]);
        home.write(Some(Unfinished::Down));
        assert_eq!(next(&mut watcher), [STOPPED, "pod.failed"]);
        assert_quiet(&mut watcher);
    }

    #[test]
    fn what_cannot_be_read_stays_what_it_was() {
        let home = Home::new();
        home.write(None);
        let mut watcher = home.watcher();
        let path = home.store.pod_dir(&home.id).join("pod.json");
        fs::write(&path, "damaged").unwrap();
        assert_quiet(&mut watcher);
        assert_eq!(watcher.pods.len(), 1);
        // Never seen in a better state.
        let lines = home.new_watcher().step().unwrap();
        let value: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["pods"], json!([]));

        home.write(Some(Unfinished::Down));
        assert_eq!(next(&mut watcher), ["pod.failed"]);
    }

    /// Nothing about its files tells that they can be read again.
    #[test]
    fn a_pod_that_could_not_be_read_for_a_while_is_read_again() {
        let home = Home::new();
        let mut watcher = home.watcher();
        home.up();
        let path = home.store.ledger_path(&home.id);
        let good = fs::read(&path).unwrap();
        let time = fs::metadata(&path).unwrap().modified().unwrap();
        let write = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
        };
        write(("x".repeat(good.len() - 1) + "\n").as_bytes());
        let stamp = Stamp::of(&home.store, &home.id);
        assert_quiet(&mut watcher);
        write(&good);
        assert_eq!(Stamp::of(&home.store, &home.id), stamp);
        assert_eq!(events(&watcher.step().unwrap()), UP);
        assert_quiet(&mut watcher);
    }

    #[test]
    fn records_that_are_missing_are_no_teardown() {
        let home = Home::new();
        home.up();
        let mut watcher = home.watcher();
        let dir = home.store.pod_dir(&home.id);
        let away = home.store.home().join("away");
        for path in [dir.join("pod.json"), dir] {
            fs::rename(&path, &away).unwrap();
            assert_quiet(&mut watcher);
            fs::rename(&away, &path).unwrap();
            assert_quiet(&mut watcher);
        }
        // Who comes now does not know the pod, but does not take that for nothing either.
        fs::rename(home.store.pod_dir(&home.id).join("pod.json"), &away).unwrap();
        assert_eq!(home.watcher().unreadable.len(), 1);
        fs::rename(&away, home.store.pod_dir(&home.id).join("pod.json")).unwrap();
        // What becomes of its processes is told all the same.
        fs::rename(home.store.pod_dir(&home.id), &away).unwrap();
        home.alive.replace(vec![S]);
        assert_eq!(next(&mut watcher), ["service.exited gone"]);
    }

    #[test]
    fn a_home_that_went_away_is_an_error() {
        let home = Home::new();
        // Not there yet: that is no error.
        assert_quiet(&mut home.watcher());
        home.up();
        let mut watcher = home.watcher();
        let away = home.store.home().with_extension("away");
        fs::rename(home.store.home(), &away).unwrap();
        let error = watcher.step().unwrap_err();
        assert!(error.to_string().contains("not there any more"), "{error}");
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
