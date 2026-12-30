//! The subcommands of `bp`: each runs one and prints its result.

use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::ledger::{self, Kind, ResourceState, Status};
use crate::logs::read;
use crate::plugins::Outbox;
use crate::proc::{self, ProcId};
use crate::report::{Failure, Pod, Resource, SCHEMA, Undone};
use crate::runlog;
pub use crate::runlog::{exit_exec, logged};
use crate::{
    config, console, down, events, fsutil, gc, pod, services, status, supervisor, up, worktree,
};

/// Exit code of `bp down` when resources are left behind. 1 means teardown could not run at all;
/// 2 is taken by usage errors.
const EXIT_LEFTOVERS: u8 = 3;

/// Exit codes of `bp status` when the pod is not healthy. Two, because what to do differs: act on the
/// hint for a degraded pod, but wait for whoever works on a busy one.
const EXIT_DEGRADED: u8 = 4;
const EXIT_BUSY: u8 = 5;
const EXIT_LIMIT: u8 = 6;

/// Ends a command that failed with `error`.
pub fn fail(error: &anyhow::Error, json: bool) -> ExitCode {
    let failure = Failure::new(error);
    runlog::error(failure.code);
    explain(error, &failure);
    if json {
        document(&json!({ "schema": SCHEMA, "error": failure }));
    }
    ExitCode::FAILURE
}

/// `error` and what to do about it, on stderr.
fn explain(error: &anyhow::Error, failure: &Failure) {
    notice(format_args!("{error:#}"));
    for line in failure.hint.iter().flat_map(|hint| hint.lines()) {
        notice(format_args!("{line}"));
    }
}

/// `bp config`.
pub fn config(path: Option<&OsStr>, json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("config").entered();
    let wt = worktree::Worktree::resolve(path)?;
    runlog::pod(&pod::pod_id(&wt.root));
    let config = config::Config::load(&wt.root, wt.main_checkout.as_deref())?;
    if json {
        print_document(&json!({ "schema": SCHEMA, "config": config }))?;
    } else {
        print_out(toml::to_string(&config)?.trim_end())?;
    }
    Ok(ExitCode::SUCCESS)
}

/// `bp ls`.
pub fn ls(json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("ls").entered();
    let pods = status::list::scan(&pod::Store::open()?)?;
    if json {
        print_document(&json!({"schema": SCHEMA, "pods": pods}))?;
    } else {
        print_out(&status::list::text(&pods))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// `bp events`. Unlike other commands it prints a document per line, so an error is one line, too.
pub fn events() -> ExitCode {
    let watch = || -> Result<std::convert::Infallible> {
        let store = pod::Store::open()?;
        // On Windows the directory it was called from could not be removed while it runs. The home is
        // there: the run log is in it.
        let _ = std::env::set_current_dir(store.home());
        events::watch(&store, |line| {
            let mut out = io::stdout().lock();
            // In one piece: whatever ends us leaves no half of a line.
            out.write_all(format!("{line}\n").as_bytes())?;
            out.flush()
        })
    };
    let Err(error) = watch();
    // Whoever read our output has seen enough.
    if error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
    {
        return ExitCode::SUCCESS;
    }
    runlog::error(crate::report::Code::of(&error));
    notice(format_args!("{error:#}"));
    let document = json!({ "schema": SCHEMA, "error": Failure::new(&error) });
    let _ = print_out(&document.to_string());
    ExitCode::FAILURE
}

/// `bp usage`.
pub fn usage(path: Option<&OsStr>, json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("usage").entered();
    let wt = worktree::Worktree::resolve(path)?;
    runlog::pod(&pod::pod_id(&wt.root));
    let config = config::Config::load(&wt.root, wt.main_checkout.as_deref())?;
    let usage = crate::admission::usage(&pod::Store::open()?, &config)?;
    if json {
        print_document(&json!({"schema": SCHEMA, "usage": usage}))?;
    } else {
        let max = usage
            .max_pods
            .map_or_else(|| "unset".into(), |n| n.to_string());
        let min = usage
            .min_free_memory
            .map_or_else(|| "unset".into(), |n| format!("{} MiB", n >> 20));
        print_out(&format!("pods: {} (max_pods: {max})", usage.pods.len()))?;
        print_out(&format!(
            "available memory: {} MiB (min_free_memory: {min})",
            usage.available_memory >> 20
        ))?;
        match usage.reason {
            Some(reason) => print_out(&format!("can_up: no ({reason})"))?,
            None => print_out("can_up: yes")?,
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `bp doctor`.
pub fn doctor(path: Option<&OsStr>, json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("doctor").entered();
    const EMPTY: &str = "No uncovered ignored paths.";
    let wt = worktree::Worktree::resolve_with_git(path, worktree::git())?;
    runlog::pod(&pod::pod_id(&wt.root));
    let config = config::Config::load(&wt.root, wt.main_checkout.as_deref())?;
    let Some(main) = wt.main_checkout.as_deref() else {
        bail!("doctor needs a main checkout with a .git directory");
    };
    let uncovered = crate::doctor::uncovered(main, &config.file)?;
    if json {
        print_document(&json!({ "schema": SCHEMA, "uncovered": uncovered }))?;
    } else if uncovered.is_empty() {
        print_out(EMPTY)?;
    } else {
        for path in uncovered {
            if path == EMPTY
                || path.contains(char::is_control)
                || path.starts_with('"')
                || path.trim() != path
            {
                print_out(&format!("{path:?}"))?;
            } else {
                print_out(&path)?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `bp up`. Prints each resource as soon as it is done. Nothing here may panic because nobody reads the
/// output any more: that would end `up` halfway.
pub fn up(path: Option<&OsStr>, replace_mark: bool, json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("up").entered();
    let wt = worktree::Worktree::resolve(path)?;
    let id = pod::pod_id(&wt.root);
    // First of all: whatever fails from here on, the caller sees for which worktree.
    say(json, format_args!("pod {id} ({})", wt.root.display()));
    runlog::pod(&id);
    let mut outbox = Outbox::default();
    let result = bring_up(&wt, replace_mark, json, &mut outbox);

    let pod = Pod {
        id: &id,
        worktree: &wt.root,
        main_checkout: wt.main_checkout.as_deref(),
        unfinished: None,
    };
    // `null` if they could not be read.
    let shown = |resources: Option<&Vec<ResourceState>>| -> Value {
        json!(resources.map(|all| all.iter().map(Resource::new).collect::<Vec<_>>()))
    };
    let code = match result {
        Ok(report) => {
            let (text, outcome) = match report.outcome {
                up::Outcome::Created => ("up", "created"),
                up::Outcome::Restarted => ("up again", "restarted"),
                up::Outcome::AlreadyUp => ("already up", "already_up"),
            };
            say(json, format_args!("{text}"));
            if json {
                document(&json!({
                    "schema": SCHEMA,
                    "outcome": outcome,
                    "pod": pod,
                    "resources": shown(report.resources.as_ref()),
                    "warnings": report.warnings,
                }));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            let refused = e.downcast_ref::<crate::admission::Refused>();
            let failure = Failure::of_up(&e, &wt.root);
            runlog::error(failure.code);
            explain(&e, &failure);
            if json {
                let recorded = match e.downcast_ref::<up::Failed>() {
                    Some(failed) => failed.recorded.clone(),
                    None => pod::Store::open()
                        .ok()
                        .and_then(|store| up::recorded(&store, &id)),
                };
                let mut doc = json!({
                    "schema": SCHEMA,
                    "pod": pod,
                    "resources": shown(recorded.as_ref()),
                    "error": failure,
                });
                if let Some(refused) = refused {
                    doc["admission"] = json!(refused);
                }
                document(&doc);
            }
            if refused.is_some() {
                ExitCode::from(EXIT_LIMIT)
            } else {
                ExitCode::FAILURE
            }
        }
    };
    // The result is out, and nothing that plugins do can change it.
    outbox.deliver();
    Ok(code)
}

fn bring_up(
    wt: &worktree::Worktree,
    replace_mark: bool,
    json: bool,
    outbox: &mut Outbox,
) -> Result<up::Report> {
    let config = config::Config::load(&wt.root, wt.main_checkout.as_deref())?;
    let store = pod::Store::open()?;
    let launcher = supervisor::Launcher::current_exe()?;
    let width = up::planned_width(&config);
    let report = up::up(
        &store,
        wt,
        &config,
        &launcher,
        replace_mark,
        outbox,
        |holder| match holder {
            Some(holder) => notice(format_args!("waiting for {holder} to finish")),
            None => notice(format_args!(
                "waiting for another branchpod process on this worktree"
            )),
        },
        |item| {
            let took = item.took.map(|took| format!("{:.1}s", took.as_secs_f64()));
            let took = took.unwrap_or_default();
            say(
                json,
                format_args!(
                    "  {:<10} {:<width$} {took:>7}  {}",
                    item.kind, item.name, item.detail
                ),
            );
        },
    )?;
    for warning in &report.warnings {
        notice(format_args!("warning: {warning}"));
    }
    Ok(report)
}

/// A line of the text output of `up` and `down`: on stdout, or with `--json`, where the document is all
/// that may be there, on stderr. Unlike `println!` it does not panic when nobody reads it any more.
fn say(json: bool, text: std::fmt::Arguments) {
    let _ = if json {
        writeln!(io::stderr(), "{text}")
    } else {
        writeln!(io::stdout(), "{text}")
    };
}

/// Prints the document of `--json`, for a command that only looks: without it there is no result.
fn print_document(document: &Value) -> io::Result<()> {
    print_out(&format!("{document:#}"))
}

/// The same for what has been done, or has failed, already: that it cannot be written changes nothing.
fn document(document: &Value) {
    let _ = print_document(document);
}

/// `bp prune`.
pub fn prune(
    path: Option<&Path>,
    scan: Option<&Path>,
    yes: bool,
    force: bool,
    json: bool,
) -> Result<ExitCode> {
    let _command = tracing::info_span!("prune").entered();
    let store = pod::Store::open()?;
    let (outcome, candidates) = match (path, scan) {
        (None, Some(dir)) if !yes && !force => ("scan", crate::prune::scan(&store, dir)?),
        (Some(path), None) => (
            if yes { "removed" } else { "dry_run" },
            vec![crate::prune::one(&store, path, yes, force)?],
        ),
        _ => bail!("expected one path or --scan DIR"),
    };
    if json {
        let result = json!({"schema": SCHEMA, "outcome": outcome, "candidates": candidates});
        if yes {
            document(&result);
        } else {
            print_document(&result)?;
        }
    } else {
        for item in candidates {
            print_out(&format!(
                "{outcome}: {} ({})",
                item.path.display(),
                item.description()
            ))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `bp status`.
pub fn status(path: Option<&OsStr>, json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("status").entered();
    let store = pod::Store::open()?;
    let (target, meta) = find_pod(&store, path)?;
    runlog::pod(&pod::pod_id(&target));
    let report = match meta {
        Some(meta) => status::look(
            &store.pod_dir(&meta.id),
            || read_pod(&store, &meta.id),
            |sure| at_work(&store, &meta.id, sure),
        )?,
        None => None,
    };
    let path = target.to_string_lossy();
    let Some(mut report) = report else {
        if json {
            print_document(&json!({
                "schema": SCHEMA, "path": path, "pod": null, "resources": [], "health": null,
            }))?;
        } else {
            print_out(&format!("no pod for {path}"))?;
            print_incident(&pod::pod_id(&target))?;
        }
        return Ok(ExitCode::SUCCESS);
    };
    report.look_before_down(&store);
    if json {
        let pod = Pod {
            unfinished: report.pod.unfinished,
            ..Pod::new(&report.pod)
        };
        print_document(&json!({
            "schema": SCHEMA,
            "path": path,
            "pod": pod,
            "resources": report.resources,
            "health": report.health,
        }))?;
    } else {
        print_out(report.text(ledger::now_ms()).trim_end())?;
        print_incident(&report.pod.id)?;
    }
    Ok(match report.health.state {
        status::Health::Healthy => ExitCode::SUCCESS,
        status::Health::Degraded => ExitCode::from(EXIT_DEGRADED),
        status::Health::Busy => ExitCode::from(EXIT_BUSY),
    })
}

fn print_incident(id: &str) -> io::Result<()> {
    if let Some(path) = runlog::incident(id) {
        print_out(&format!("Last failed up/down: {}", path.display()))?;
    }
    Ok(())
}

/// Prints `text` and a newline. Whoever does not want to read all of it (`| head`) need not.
fn print_out(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match writeln!(out, "{text}").and_then(|()| out.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// The `bp` that works on the pod, if any. Its record is enough to look closer; without one a free
/// lock is taken for a moment only to be `sure`.
fn at_work(store: &pod::Store, id: &str, sure: bool) -> Option<String> {
    let holder = store.holder(id);
    if !(sure || holder.is_some()) || !store.is_pod_locked(id) {
        return None;
    }
    Some(holder.map_or_else(|| "another branchpod process".to_owned(), |h| h.to_string()))
}

/// What is recorded about pod `id`; `None` if it is torn down.
fn read_pod(store: &pod::Store, id: &str) -> Result<Option<status::Recorded>> {
    let Some(meta) = store.meta(id)? else {
        return Ok(None);
    };
    let resources = read_resources(store, &meta)?;
    // Not the pod that `meta` says any more: its state has just been removed.
    if resources.is_empty() && !is_there(store, &meta) {
        return Ok(None);
    }
    Ok(Some(status::Recorded { meta, resources }))
}

/// Whether the pod still exists.
fn is_there(store: &pod::Store, meta: &pod::PodMeta) -> bool {
    store.pod_dir(&meta.id).join("pod.json").exists()
}

/// An explicit path must name the root. From a subdirectory, do not cross a recorded
/// worktree whose .git disappeared: Git would silently pick the enclosing repository.
fn exec_worktree(store: &pod::Store, path: Option<&OsStr>) -> Result<worktree::Worktree> {
    let wt = worktree::Worktree::resolve_with_git(path, worktree::git())?;
    let start = match path {
        Some(p) => worktree::canonical(Path::new(p))?,
        None => worktree::canonical(&std::env::current_dir()?)?,
    };
    for dir in start.ancestors() {
        if pod::same_path(dir, &wt.root) {
            return Ok(wt);
        }
        if path.is_some() || store.meta(&pod::pod_id(dir))?.is_some() {
            bail!(
                "{} is not a worktree root; refusing to run in {}",
                dir.display(),
                wt.root.display()
            );
        }
    }
    bail!("{} is not inside {}", start.display(), wt.root.display());
}

/// `bp exec`. Return a full process status only after the pod lock has been dropped.
pub fn exec(path: Option<&OsStr>, argv: &[String]) -> Result<i32> {
    let _command = tracing::info_span!("exec").entered();
    let store = pod::Store::open()?;
    let wt = exec_worktree(&store, path)?;
    let id = pod::pod_id(&wt.root);
    runlog::pod(&id);
    let lock = store.lock_pod(&id, "exec", |holder| match holder {
        Some(h) => notice(format_args!("pod {id} is busy: waiting for {h}")),
        None => notice(format_args!("pod {id} is busy: waiting")),
    })?;
    let Some(meta) = store.meta(&id)? else {
        bail!("no pod for {}; run `branchpod up` first", wt.root.display());
    };
    let config = config::Config::load(&wt.root, wt.main_checkout.as_deref())?;
    let resources = up::live(store.resources(&id)?);
    let restored = crate::resume::preflight(&config, &wt, &meta, &resources, |_, _, _| Ok(()))
        .map_err(|error| {
            let error = crate::resume::before_down(error, &store, &id);
            if error.is::<crate::resume::DownFirst>() || error.is::<crate::mark::OtherHome>() {
                let hint = Failure::of_up(&error, &wt.root).hint.unwrap_or_default();
                anyhow::anyhow!("{error:#}\n{hint}")
            } else {
                error
            }
        })?;
    let args = argv
        .iter()
        .enumerate()
        .map(|(i, arg)| {
            restored
                .vars
                .render_text(arg)
                .with_context(|| format!("exec argument {i}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let (program, args) = args.split_first().context("missing program")?;
    if program.is_empty() {
        bail!("empty exec program");
    }
    let prepare = |cmd: &mut std::process::Command| {
        worktree::clear_git_env(cmd);
        lock.mark_child(&id, cmd);
    };
    if let Some(spec) = &config.readiness {
        crate::readiness::plan(spec, &restored.vars)?.run_with(&wt.root, prepare)?;
    }
    let program = crate::commands::resolve_program(program, &wt.root, &Default::default());
    let mut cmd = std::process::Command::new(program);
    prepare(&mut cmd);
    console::keep_waiting_on_interrupt().context("cannot handle Ctrl+C")?;
    cmd.args(args).current_dir(&wt.root);
    let span = crate::diagnostics::command("exec", &cmd);
    let status = cmd.status().context("cannot run exec program")?;
    span.record("status", tracing::field::display(status));
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Ok(128 + signal);
    }
    status.code().context("exec program returned no exit code")
}

/// `bp down`.
pub fn down(path: Option<&OsStr>, json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("down").entered();
    let store = pod::Store::open()?;
    let (target, meta) = find_pod(&store, path)?;
    runlog::pod(&pod::pod_id(&target));
    let Some(meta) = meta else {
        return Ok(no_pod_to_tear_down(&target, json));
    };
    let lock = store.lock_pod(&meta.id, "down", |holder| match holder {
        Some(h) => notice(format_args!("pod {} is busy: waiting for {h}", meta.id)),
        None => notice(format_args!("pod {} is busy: waiting", meta.id)),
    })?;
    // A previous holder may have removed pod.json but failed to remove the directory.
    // Finding no pod is not a successful teardown and must not clear that incident.
    let Some(meta) = store
        .find_by_worktree(&meta.worktree)
        .inspect_err(|_| runlog::outcome(&meta.id, true))?
    else {
        return Ok(no_pod_to_tear_down(&target, json));
    };
    let worktree = meta.worktree.display();
    say(json, format_args!("pod {} ({worktree})", meta.id));
    let mut outbox = Outbox::default();
    let result = outbox.observe(&store, &meta.id, &meta.plugins, false, || {
        down::teardown(&store, &meta)
    });
    runlog::outcome(&meta.id, !result.as_ref().is_ok_and(down::Report::is_clean));
    let report = result?;
    let mut out = teardown_result(&meta, &report, json, false);
    if json {
        out["schema"] = json!(SCHEMA);
        out["path"] = json!(target.to_string_lossy());
        document(&out);
    }
    // A plugin may call us for this very pod.
    drop(lock);
    outbox.deliver();
    Ok(if report.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_LEFTOVERS)
    })
}

/// `bp gc`.
pub fn gc(json: bool) -> Result<ExitCode> {
    let _command = tracing::info_span!("gc").entered();
    let store = pod::Store::open()?;
    let mut outbox = Outbox::default();
    let mut pods = Vec::new();
    let mut failed = false;
    let mut left = false;
    let service_gc: Vec<Value> = Vec::new();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut service_gc = service_gc;
    for id in gc::ids(&store)? {
        let _step = tracing::info_span!("gc_pod", pod = id.as_str()).entered();
        runlog::pod(&id);
        let result = match gc::collect(&store, &id, &mut outbox, |meta| {
            say(json, format_args!("pod {id} ({})", meta.worktree.display()));
        }) {
            Ok(None) => continue,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Ok(Some(gc::Outcome::Services(sweep))) => {
                match sweep {
                    Ok(gc::ServiceSweep::Busy) => {
                        say(json, format_args!("services of {id}: busy, skipped"));
                        service_gc.push(json!({"id":id,"outcome":"busy"}));
                    }
                    Ok(gc::ServiceSweep::Left(e)) => {
                        left = true;
                        notice(format_args!("services of {id}: {e:#}"));
                        service_gc.push(
                            json!({"id":id,"outcome":"left","error":gc_failure(Some(&id), &e)}),
                        );
                    }
                    Err(e) => {
                        failed = true;
                        notice(format_args!("services of {id}: {e:#}"));
                        service_gc.push(
                            json!({"id":id,"outcome":"failed","error":gc_failure(Some(&id), &e)}),
                        );
                    }
                    Ok(gc::ServiceSweep::Checked(results)) => {
                        for (name, result) in results {
                            let item = match result {
                                Err(error) => {
                                    let (outcome, e) = match error {
                                        gc::ServiceError::Left(e) => {
                                            left = true;
                                            ("left", e)
                                        }
                                        gc::ServiceError::Failed(e) => {
                                            failed = true;
                                            ("failed", e)
                                        }
                                    };
                                    notice(format_args!("service {name} of {id}: {e:#}"));
                                    json!({"id":id,"name":name,"outcome":outcome,"error":gc_failure(Some(&id), &e)})
                                }
                                Ok(()) => {
                                    say(json, format_args!("service {name} of {id}: destroyed"));
                                    json!({"id":id,"name":name,"outcome":"destroyed"})
                                }
                            };
                            service_gc.push(item);
                        }
                    }
                }
                continue;
            }
            Ok(Some(gc::Outcome::Busy(meta))) => {
                say(json, format_args!("pod {id}: busy, skipped"));
                match meta {
                    Some(meta) => json!({"pod": Pod::new(&meta), "outcome": "busy"}),
                    None => json!({"id": id, "outcome": "busy"}),
                }
            }
            Ok(Some(gc::Outcome::Done(meta, report))) => {
                left |= !report.is_clean();
                teardown_result(&meta, &report, json, true)
            }
            Err(e) => {
                failed = true;
                let failure = gc_failure(Some(&id), &e);
                explain(&e.context(format!("pod {id}")), &failure);
                json!({"id": id, "outcome": "failed", "error": failure})
            }
        };
        pods.push(result);
    }
    let mut port_gc = Vec::new();
    match gc::port_snapshot(&store) {
        Err(e) => {
            failed = true;
            notice(format_args!("port registry: {e:#}"));
            port_gc.push(json!({"outcome":"failed", "error":gc_failure(None, &e)}));
        }
        Ok(snapshot) => {
            let ids: std::collections::BTreeSet<_> =
                snapshot.values().map(|owner| &owner.pod).collect();
            for id in ids {
                let _step = tracing::info_span!("gc_ports", pod = id.as_str()).entered();
                port_gc.push(match gc::collect_ports(&store, id, &snapshot) {
                    Ok(None) => continue,
                    Ok(Some(gc::PortOutcome::Busy)) => {
                        say(json, format_args!("ports of {id}: busy, skipped"));
                        json!({"id":id, "outcome":"busy"})
                    }
                    Ok(Some(gc::PortOutcome::Released(ports))) => {
                        say(json, format_args!("ports of {id}: released {ports:?}"));
                        json!({"id":id, "outcome":"released", "ports":ports})
                    }
                    Err(e) => {
                        failed = true;
                        notice(format_args!("ports of {id}: {e:#}"));
                        json!({"id":id, "outcome":"failed", "error":gc_failure(Some(id), &e)})
                    }
                });
            }
        }
    }
    if json {
        let mut doc = json!({"schema": SCHEMA, "pods": pods});
        if !service_gc.is_empty() {
            doc["service_gc"] = Value::Array(service_gc);
        }
        if !port_gc.is_empty() {
            doc["port_gc"] = Value::Array(port_gc);
        }
        document(&doc);
    } else if pods.is_empty() && port_gc.is_empty() && service_gc.is_empty() {
        say(false, format_args!("nothing to collect"));
    }
    outbox.deliver();
    Ok(if failed {
        ExitCode::FAILURE
    } else if left {
        ExitCode::from(EXIT_LEFTOVERS)
    } else {
        ExitCode::SUCCESS
    })
}

// Unlike a command-level error, each failure collected by gc has its own scope.
fn gc_failure(pod: Option<&str>, error: &anyhow::Error) -> Failure {
    let failure = Failure::new(error);
    runlog::gc_error(pod, failure.code);
    failure
}

fn teardown_result(
    meta: &pod::PodMeta,
    report: &down::Report,
    json: bool,
    collecting: bool,
) -> Value {
    for s in &report.steps {
        let outcome = s.outcome().replace('_', " ");
        say(
            json,
            format_args!("  {outcome:<15} {:<10} {}", s.kind, s.name),
        );
    }
    for s in &report.steps {
        if let Some(text) = s.notice {
            notice(format_args!("{} {}: {text}", s.kind, s.name));
        }
    }
    for s in report.leftovers() {
        let error = s.error.as_deref().unwrap_or_default();
        notice(format_args!("{} {}: {error}", s.kind, s.name));
    }
    if let Some(e) = &report.state_error {
        notice(format_args!("{e}"));
    }
    let mut out = json!({
        "pod": Pod::new(meta),
        "resources": report.steps.iter().map(Undone::new).collect::<Vec<_>>(),
    });
    if report.is_clean() {
        say(json, format_args!("clean"));
        out["outcome"] = json!("clean");
    } else {
        let left = report.leftovers().count();
        if left > 0 {
            notice(format_args!("{left} resource(s) left behind"));
        }
        let hint = if report.leftovers().any(|s| s.needs_gc) {
            "inspect the labelled resources; if the worktree is already missing, run branchpod gc"
                .to_owned()
        } else if left > 0 && report.leftovers().all(|s| s.stuck) {
            "remove by hand what still exists, and use a worktree at another path".to_owned()
        } else if collecting {
            "fix the cause and run branchpod gc again".to_owned()
        } else {
            let path = up::quote(&meta.worktree);
            let caution = crate::report::caution(meta.caution.as_ref());
            format!("{caution}fix the cause and run it again: branchpod down {path}")
        };
        for line in hint.lines() {
            notice(format_args!("{line}"));
        }
        out["outcome"] = json!("left");
        out["hint"] = json!(hint);
        if let Some(e) = &report.state_error {
            out["state_error"] = json!(e);
        }
    }
    out
}

fn no_pod_to_tear_down(target: &Path, json: bool) -> ExitCode {
    let path = target.to_string_lossy();
    say(json, format_args!("no pod for {path}"));
    if json {
        document(&json!({
            "schema": SCHEMA, "outcome": "no_pod", "path": path, "pod": null, "resources": [],
        }));
    }
    ExitCode::SUCCESS
}

/// Lines `bp logs` prints unless told otherwise: enough to see a failure, without flooding the
/// context of an agent.
const LOG_LINES: u64 = 200;

/// The value of `bp logs --lines`.
#[derive(Debug, Clone, Copy)]
pub struct Lines(read::Lines);

impl FromStr for Lines {
    type Err = String;

    fn from_str(text: &str) -> Result<Lines, String> {
        match text {
            "all" => Ok(Lines(read::Lines::All)),
            _ => text
                .parse()
                .map(|n| Lines(read::Lines::Last(n)))
                .map_err(|_| "must be a number or `all`".to_owned()),
        }
    }
}

/// `bp logs`.
pub fn logs(
    service: Option<&str>,
    path: Option<&OsStr>,
    follow: bool,
    lines: Option<Lines>,
) -> Result<ExitCode> {
    let _command = tracing::info_span!("logs").entered();
    match print_logs(service, path, follow, lines) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        // Whoever read our output (`| head`) has seen enough.
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => Err(e),
    }
}

fn print_logs(
    name: Option<&str>,
    path: Option<&OsStr>,
    follow: bool,
    lines: Option<Lines>,
) -> Result<()> {
    let store = pod::Store::open()?;
    let (target, meta) = find_pod(&store, path)?;
    runlog::pod(&pod::pod_id(&target));
    let Some(meta) = meta else {
        bail!("no pod for {}", target.display());
    };
    let read = || read_resources(&store, &meta);
    let up_runs = || up_runs(&store, &meta.id);
    let resources = if follow {
        await_record(name, read, up_runs)?
    } else if name.is_none() {
        let (resources, up_runs) = read_settled(|r| service_names(r).len() == 1, read, up_runs)?;
        if up_runs {
            notice(format_args!(
                "service {} is the only one so far, and `branchpod up` is running",
                service_names(&resources).join(", ")
            ));
        }
        resources
    } else {
        read()?
    };
    let known = service_names(&resources);
    let service = match (name, &known[..]) {
        (_, []) if !is_there(&store, &meta) => bail!("no pod for {}", target.display()),
        (_, []) => bail!("pod {} has no services", meta.id),
        (Some(name), _) => name,
        (None, [only]) => only,
        (None, _) => bail!(
            "pod {} has several services, name one of them: {}",
            meta.id,
            known.join(", ")
        ),
    };
    let Some(resource) = find_service(&resources, service) else {
        bail!(
            "pod {} has no service {service:?}; it has: {}",
            meta.id,
            known.join(", ")
        );
    };

    let record = record_of(resource);
    let log = services::recorded_log(record.as_ref(), &store.pod_dir(&meta.id), service);
    let mut out = console::Output::stdout();
    let cursor = match read::Snapshot::open(&log)? {
        Some(mut snapshot) => {
            let wanted = lines.map_or(read::Lines::Last(LOG_LINES), |l| l.0);
            let more = snapshot.tail(wanted, |bytes| out.write(bytes))?;
            if more && lines.is_none() && !follow {
                notice(format_args!(
                    "the last {LOG_LINES} lines of service {service}; \
                     `--lines all` prints everything"
                ));
            }
            snapshot.end()
        }
        None if follow && resource.status == Status::Pending => read::Cursor::start(&log),
        None => match &resource.error {
            Some(e) => bail!("service {service:?} has no log; it failed: {e}"),
            None => bail!("service {service:?} has no log"),
        },
    };
    if !follow {
        return Ok(out.finish()?);
    }
    let started = record.and_then(|r| r.process);
    let mut failure = None;
    if resource.status == Status::Pending && started.is_none() {
        notice(format_args!(
            "service {service} has not started yet; waiting"
        ));
    }

    let end = read::follow(
        cursor,
        || service_state(service, started, read, up_runs, &mut failure),
        |item| match item {
            read::Item::Data(bytes) => out.write(bytes),
            read::Item::Skipped(n) => {
                notice(format_args!(
                    "{n} part(s) of the log were removed before they could be read"
                ));
                Ok(())
            }
        },
    )?;
    out.finish()?;
    if let Some(e) = failure {
        bail!("service {service:?} did not start: {e}");
    }
    match end {
        read::End::Exited => notice(format_args!("service {service} is not running any more")),
        read::End::StillWritten => notice(format_args!(
            "service {service} is not running any more, but something it started still \
             writes to its log"
        )),
        read::End::Gone if is_there(&store, &meta) => {
            notice(format_args!("service {service} was started again"));
        }
        read::End::Gone => notice(format_args!("pod {} was torn down", meta.id)),
    }
    Ok(())
}

fn find_service<'a>(resources: &'a [ResourceState], name: &str) -> Option<&'a ResourceState> {
    resources
        .iter()
        .find(|r| r.kind == Kind::Service && r.name == name)
}

fn service_names(resources: &[ResourceState]) -> Vec<&str> {
    resources
        .iter()
        .filter(|r| r.kind == Kind::Service)
        .map(|r| r.name.as_str())
        .collect()
}

fn record_of(resource: &ResourceState) -> Option<services::Record> {
    serde_json::from_value(resource.data.clone()).ok()
}

/// A line for the user on stderr. Unlike `eprintln!` it does not panic when nobody reads it any more
/// (`2>&1 | head`).
pub(crate) fn notice(text: std::fmt::Arguments) {
    let _ = writeln!(io::stderr(), "branchpod: {text}");
}

fn read_resources(store: &pod::Store, meta: &pod::PodMeta) -> Result<Vec<ResourceState>> {
    match fsutil::retry_any(|| store.resources(&meta.id)) {
        Ok(resources) => Ok(resources),
        // Read in the middle of the removal of the pod's state.
        Err(_) if !is_there(store, meta) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Whether a `bp up` of the pod is running: it holds the pod lock until its last record is written.
/// Ask only when it matters, a free lock is taken for a moment.
fn up_runs(store: &pod::Store, id: &str) -> bool {
    store.is_pod_locked(id)
        && store
            .holder(id)
            .is_none_or(|h| !matches!(h.command.as_str(), "down" | "gc" | "exec"))
}

/// The ledger, and whether a running `bp up` may still change what is `open` in it.
fn read_settled(
    open: impl Fn(&[ResourceState]) -> bool,
    read: impl Fn() -> Result<Vec<ResourceState>>,
    up_runs: impl Fn() -> bool,
) -> Result<(Vec<ResourceState>, bool)> {
    let resources = read()?;
    if !open(&resources) {
        return Ok((resources, false));
    }
    if up_runs() {
        return Ok((resources, true));
    }
    // `up` may have written its last record and ended since the ledger was read.
    Ok((read()?, false))
}

/// The ledger once it has a record of `service`, or once no `bp up` runs that could write one: `up`
/// records a service only when its turn comes, after the commands. Without a name, the ledger once it
/// tells whether the pod has one service or several: a single record does not while `bp up` runs.
fn await_record(
    service: Option<&str>,
    read: impl Fn() -> Result<Vec<ResourceState>>,
    up_runs: impl Fn() -> bool,
) -> Result<Vec<ResourceState>> {
    let mut wait_span = None;
    loop {
        let open = |r: &[ResourceState]| match service {
            Some(name) => find_service(r, name).is_none(),
            None => service_names(r).len() < 2,
        };
        let (resources, wait) = read_settled(open, &read, &up_runs)?;
        if !wait {
            return Ok(resources);
        }
        if wait_span.is_none() {
            match service {
                Some(name) => notice(format_args!(
                    "no service {name} yet, and `branchpod up` is running; waiting"
                )),
                None => notice(format_args!(
                    "`branchpod up` is running and may start more services; waiting for it to end \
                     (name a service to follow it at once)"
                )),
            }
            wait_span = Some(tracing::info_span!("lock_wait", registry = "up").entered());
        }
        std::thread::sleep(read::POLL);
    }
}

/// What the followed service is doing now. `started` is its process when following began: with
/// another one, this is already the next run of the pod. Why it never started, if it did not,
/// goes to `failure`.
fn service_state(
    service: &str,
    started: Option<ProcId>,
    read: impl Fn() -> Result<Vec<ResourceState>>,
    up_runs: impl Fn() -> bool,
    failure: &mut Option<String>,
) -> Result<read::State> {
    let process_of = |r: &ResourceState| record_of(r).and_then(|r| r.process);
    let starting = |r: &[ResourceState]| {
        find_service(r, service)
            .is_some_and(|r| r.status == Status::Pending && process_of(r).is_none())
    };
    let (resources, wait) = read_settled(starting, read, up_runs)?;
    if wait {
        return Ok(read::State::Active);
    }
    let Some(resource) = find_service(&resources, service) else {
        return Ok(read::State::Gone);
    };
    let process = process_of(resource);
    if started.is_some() && process != started {
        return Ok(read::State::Gone);
    }
    Ok(match (process, resource.status) {
        (Some(process), _) if proc::is_running(process) => read::State::Active,
        (None, Status::Pending) => {
            *failure = Some(
                "`branchpod up` ended before it recorded the start; see `branchpod status`".into(),
            );
            read::State::Exited
        }
        (None, Status::Failed) => {
            *failure = resource.error.clone();
            read::State::Exited
        }
        _ => read::State::Exited,
    })
}

/// `bp supervise`: the supervisor process of a pod.
pub fn supervise(endpoint: &str) -> Result<ExitCode> {
    let _subscriber = crate::diagnostics::install(false, None, true);
    supervisor::serve(endpoint, supervisor::TetherCheck::On)?;
    Ok(ExitCode::SUCCESS)
}

/// Finds the pod of the worktree whose root is `path`; without a path, of the worktree the current
/// directory is in. A recorded pod is preferred, so a worktree that is already gone is still found,
/// however the caller spells its path (recorded paths are canonical); a path that does not exist has
/// no other pod.
///
/// Git is not asked about a path: what `git worktree remove` leaves behind may be in no repository,
/// in a broken one, or in the main checkout, whose pod is not the one that is meant.
fn find_pod(store: &pod::Store, path: Option<&OsStr>) -> Result<(PathBuf, Option<pod::PodMeta>)> {
    let target = match path {
        Some(p) => {
            worktree::reject_placeholder(p)?;
            std::path::absolute(p)?
        }
        None => std::env::current_dir()?,
    };
    // Recorded paths are canonical; try the spelling as given too, in case one is not.
    if let Some(meta) = store.find_by_worktree(&target)? {
        return Ok((target, Some(meta)));
    }
    let target = worktree::normalize(&target)?;
    if let Some(meta) = store.find_by_worktree(&target)? {
        return Ok((target, Some(meta)));
    }
    if !target.exists() {
        return Ok((target, None));
    }
    if path.is_none() {
        let wt = worktree::Worktree::resolve(Some(target.as_os_str()))?;
        let meta = store.find_by_worktree(&wt.root)?;
        return Ok((wt.root, meta));
    }
    // `up` takes a directory inside a worktree for that worktree. "No pod" would make whoever passes
    // the same to `down` believe that nothing is left.
    let pods = store.list()?;
    for dir in target.ancestors() {
        if pods.iter().any(|p| pod::same_path(&p.worktree, dir)) {
            return Err(worktree::NotAWorktree(format!(
                "{} is not a worktree root; it lies inside {}, which has a pod",
                target.display(),
                dir.display()
            ))
            .into());
        }
        // The root of another worktree, or what is left of one: `up` goes no further either.
        if dir.join(".git").symlink_metadata().is_ok() {
            break;
        }
    }
    Ok((target, None))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn service(status: Status, process: Option<ProcId>) -> Vec<ResourceState> {
        vec![ResourceState {
            kind: Kind::Service,
            name: "web".into(),
            status,
            data: json!({ "run": ["x"], "cwd": "/wt", "process": process }),
            error: None,
        }]
    }

    /// Reads that give one answer after the other.
    fn reads(mut answers: Vec<Vec<ResourceState>>) -> impl Fn() -> Result<Vec<ResourceState>> {
        answers.reverse();
        let answers = RefCell::new(answers);
        move || Ok(answers.borrow_mut().pop().expect("one read too many"))
    }

    fn me() -> ProcId {
        proc::identify(std::process::id()).unwrap()
    }

    /// The lock would be taken for a moment before each look at the log.
    #[test]
    fn the_pod_lock_of_a_started_service_is_left_alone() {
        let gone = ProcId { start: 1, ..me() };
        for (resources, expected) in [
            (service(Status::Live, Some(me())), read::State::Active),
            (service(Status::Live, Some(gone)), read::State::Exited),
            (service(Status::Destroyed, Some(gone)), read::State::Exited),
            (service(Status::Failed, None), read::State::Exited),
            (Vec::new(), read::State::Gone),
        ] {
            let up_runs = || panic!("asked about the lock");
            let read = reads(vec![resources]);
            let state = service_state("web", None, read, up_runs, &mut None).unwrap();
            assert_eq!(state, expected);
        }
        let found = await_record(
            Some("web"),
            reads(vec![service(Status::Pending, None)]),
            || panic!("asked about the lock"),
        );
        assert_eq!(found.unwrap().len(), 1);
    }

    #[test]
    fn a_service_started_just_before_up_ended_is_running() {
        let answers = vec![
            service(Status::Pending, None),
            service(Status::Live, Some(me())),
        ];
        let mut failure = None;
        let state = service_state("web", None, reads(answers), || false, &mut failure).unwrap();
        assert_eq!((state, failure), (read::State::Active, None));

        let answers = vec![Vec::new(), service(Status::Live, Some(me()))];
        assert_eq!(
            await_record(Some("web"), reads(answers), || false)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn a_second_service_recorded_just_before_up_ended_is_seen() {
        let web = || service(Status::Live, Some(me()));
        let mut both = web();
        both.extend(web());
        both[1].name = "worker".into();
        let found = await_record(None, reads(vec![web(), both.clone()]), || false).unwrap();
        assert_eq!(service_names(&found), ["web", "worker"]);

        // Two are enough to know.
        let found = await_record(None, reads(vec![both]), || panic!("asked about the lock"));
        assert_eq!(found.unwrap().len(), 2);
    }

    #[test]
    fn a_pod_without_resources_is_still_a_pod() {
        let dir = tempfile::tempdir().unwrap();
        let store = pod::Store::at(dir.path().to_path_buf());
        assert!(read_pod(&store, "p").unwrap().is_none());
        let meta = json!({ "v": 1, "id": "p", "worktree": "/wt", "unfinished": "up" });
        let meta = serde_json::from_value(meta).unwrap();
        store.write_meta(&meta).unwrap();
        let pod = read_pod(&store, "p").unwrap().unwrap();
        assert_eq!((pod.meta, pod.resources), (meta, vec![]));
        // Its removal was interrupted before the last file.
        std::fs::write(store.ledger_path("p"), "").unwrap();
        std::fs::remove_file(store.pod_dir("p").join("pod.json")).unwrap();
        assert!(read_pod(&store, "p").unwrap().is_none());
    }

    #[test]
    fn another_process_is_another_run() {
        let before = ProcId { start: 1, ..me() };
        let read = reads(vec![service(Status::Live, Some(me()))]);
        let state = service_state("web", Some(before), read, || false, &mut None).unwrap();
        assert_eq!(state, read::State::Gone);
    }
}
