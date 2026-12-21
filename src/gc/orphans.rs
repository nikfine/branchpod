//! A missing control endpoint is not proof of death. Do not contact the
//! supervisor or use teardown's fallback for leaderless groups here.

use anyhow::{Context, Result, ensure};

use super::{PodMeta, ServiceSweep, Store, check_ledger, metadata, read_meta};
use crate::ledger::{Event, Kind, Ledger, ResourceState, Status};
use crate::{down, proc, services, supervisor, worktree};

pub(super) fn collect(store: &Store, meta: &PodMeta) -> Result<ServiceSweep> {
    let id = &meta.id;
    let Some(_lock) = store.try_lock_pod(id, "gc")? else {
        return Ok(ServiceSweep::Busy);
    };
    let mut results = Vec::new();
    if read_meta(store, id)?.as_ref() != Some(meta)
        || !metadata(&meta.worktree)?.is_some_and(|root| root.is_dir())
    {
        return Ok(ServiceSweep::Checked(results));
    }
    check_ledger(store, id)?;
    let resources = store.resources(id)?;
    let mut services = resources
        .iter()
        .filter(|r| r.kind == Kind::Service && r.status != Status::Destroyed)
        .peekable();
    if services.peek().is_none() {
        return Ok(ServiceSweep::Checked(results));
    }
    match eligible(meta, &resources) {
        Ok(false) => return Ok(ServiceSweep::Checked(results)),
        Err(e) => return Ok(ServiceSweep::Left(e)),
        Ok(true) => {}
    }
    let mut ledger = Ledger::open(&store.ledger_path(id))?;
    for service in services {
        let result = stop(store, id, service);
        if result.is_ok() {
            ledger.record(Kind::Service, &service.name, Event::Destroyed)?;
        }
        results.push((service.name.clone(), result));
    }
    Ok(ServiceSweep::Checked(results))
}

fn eligible(meta: &PodMeta, resources: &[ResourceState]) -> Result<bool> {
    let mut supervisors = resources
        .iter()
        .filter(|r| r.kind == Kind::Supervisor && r.status != Status::Destroyed);
    let record: supervisor::Record = down::data(supervisors.next().context("missing supervisor")?)?;
    ensure!(supervisors.next().is_none(), "ambiguous supervisor");
    let process = record.process.context("unknown supervisor identity")?;
    ensure!(
        (2..=i32::MAX as u32).contains(&process.pid),
        "invalid supervisor pid"
    );
    if proc::checked_start_token(process.pid).context("cannot verify supervisor exit")?
        == Some(process.start)
    {
        return Ok(false);
    }
    let mark = meta.mark.as_ref().context("missing worktree mark")?;
    let wt = worktree::Worktree {
        root: meta.worktree.clone(),
        main_checkout: meta.main_checkout.clone(),
    };
    ensure!(
        worktree::canonical(&wt.root)? == wt.root && wt.is_there() && mark.is_on(&wt)?,
        "cannot verify original worktree"
    );
    Ok(true)
}

fn stop(store: &Store, id: &str, service: &ResourceState) -> Result<()> {
    let record: services::Record = down::data(service)?;
    if let Some(process) = record.process {
        proc::receipt::stop_verified(
            process,
            record.boot.as_deref().context("unknown service boot")?,
            #[cfg(target_os = "linux")]
            record.scope.as_ref(),
            supervisor::GRACE,
        )?;
    } else {
        let attempt = record.receipt.context("unknown service identity")?;
        attempt.require_gone()?;
        proc::receipt::recover(&attempt.path(store, id), supervisor::GRACE)?;
    }
    Ok(())
}
