//! Home-wide inventory. Only the fields below cross the CLI boundary, never ledger errors or logs.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::Serialize;

use super::{Health, LOOKS, Recorded, look_with, observe};
use crate::ledger::{Kind, ResourceState, Status};
use crate::pod::{PodMeta, Store};
use crate::{down, gc, ports};

#[derive(Serialize)]
pub(crate) struct Row {
    id: String,
    worktree: Option<PathBuf>,
    state: &'static str,
    ports: BTreeMap<String, u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Error>,
}

#[derive(Serialize)]
struct Error {
    code: &'static str,
}

pub(crate) fn scan(store: &Store) -> Result<Vec<Row>> {
    let mut pods = Vec::new();
    for id in gc::ids(store)? {
        let mut row = Row {
            id,
            worktree: None,
            state: "unknown",
            ports: BTreeMap::new(),
            error: None,
        };
        match inspect(store, &mut row) {
            Ok(None) => continue, // removed meanwhile, or an empty directory
            Ok(Some(state)) => row.state = state,
            Err(code) => row.error = Some(Error { code }),
        }
        pods.push(row);
    }
    Ok(pods)
}

fn inspect(store: &Store, row: &mut Row) -> Result<Option<&'static str>, &'static str> {
    let id = &row.id;
    let Some(meta) = gc::read_meta(store, id).map_err(|_| "metadata")? else {
        return match gc::metadata(&store.ledger_path(id)) {
            Ok(None) => Ok(None),
            _ => Err("metadata"),
        };
    };
    row.worktree = Some(meta.worktree);
    // Don't read a changing ledger or contact a supervisor busy stopping a service.
    if store.probe_lock(id).map_err(|_| "lock")? {
        return Ok(Some("busy"));
    }
    let read = || read_consistent(|| gc::read_meta(store, id), || store.resources(id));
    let busy = |_| store.is_pod_locked(id).then(String::new);
    let Some(report) = look_with(None, read, busy, observe).map_err(|_| "record")? else {
        return Ok(None);
    };
    let state = match report.health.state {
        Health::Busy => return Ok(Some("busy")),
        Health::Healthy => "healthy",
        Health::Degraded => "degraded",
    };
    for view in report.resources {
        let r = view.resource;
        if r.kind == Kind::Port && r.status == Status::Live {
            let ports::Record { port } = down::data(&r).map_err(|_| "record")?;
            row.ports.insert(r.name, port);
        }
    }
    let missing = missing(&report.pod.worktree).map_err(|_| "worktree")?;
    Ok(Some(if missing { "orphaned" } else { state }))
}

// A down between the two reads can leave only destroyed resources. With the old
// metadata that would look healthy, so status would never ask for another look.
pub(super) fn read_consistent(
    mut metadata: impl FnMut() -> Result<Option<PodMeta>>,
    mut resources: impl FnMut() -> Result<Vec<ResourceState>>,
) -> Result<Option<Recorded>> {
    let Some(mut meta) = metadata()? else {
        return Ok(None);
    };
    for _ in 0..LOOKS {
        let ledger = resources();
        let Some(now) = metadata()? else {
            return Ok(None);
        };
        if now == meta {
            return Ok(Some(Recorded {
                meta,
                resources: ledger?,
            }));
        }
        meta = now;
    }
    anyhow::bail!("pod metadata kept changing")
}

fn missing(root: &Path) -> Result<bool> {
    let entry = match gc::metadata(root)? {
        Some(entry) => entry,
        None => {
            gc::check_parent(root)?;
            let Some(entry) = gc::metadata(root)? else {
                return Ok(true);
            };
            entry
        }
    };
    ensure!(entry.is_dir(), "not a directory");
    std::fs::read_dir(root)?;
    Ok(false)
}

pub(crate) fn text(pods: &[Row]) -> String {
    let mut rows = vec![(
        "POD".to_owned(),
        "STATE",
        "PORTS".to_owned(),
        "WORKTREE".to_owned(),
    )];
    let clean = |s: &str| s.replace(char::is_control, "\u{fffd}");
    for row in pods {
        let ports = row
            .ports
            .iter()
            .map(|(name, port)| format!("{name}={port}"))
            .collect::<Vec<_>>()
            .join(",");
        let path = row
            .worktree
            .as_deref()
            .and_then(Path::to_str)
            .unwrap_or("-");
        rows.push((
            clean(&row.id),
            row.state,
            if ports.is_empty() {
                "-".into()
            } else {
                clean(&ports)
            },
            clean(path),
        ));
    }
    let ids = rows.iter().map(|r| r.0.len()).max().unwrap();
    let names = rows.iter().map(|r| r.2.len()).max().unwrap();
    let mut out = String::new();
    for (id, state, ports, path) in rows {
        let _ = writeln!(out, "{id:<ids$}  {state:<8}  {ports:<names$}  {path}");
    }
    let noun = if pods.len() == 1 { "pod" } else { "pods" };
    let _ = write!(out, "{} {noun}", pods.len());
    let mut separator = ": ";
    for state in ["healthy", "degraded", "busy", "orphaned", "unknown"] {
        let count = pods.iter().filter(|pod| pod.state == state).count();
        if count > 0 {
            let _ = write!(out, "{separator}{count} {state}");
            separator = ", ";
        }
    }
    out
}
