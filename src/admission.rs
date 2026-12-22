//! One short critical section per new pod. The ledger is the registry of lasting slots;
//! a shared file lock bridges the gap before the first intent (possibly a long readiness hook).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::ledger::Status;
use crate::pod::{self, Store};
use crate::{fsutil, gc, memory};

type Pods = BTreeMap<String, PathBuf>;

#[derive(Debug, Serialize)]
pub(crate) struct Usage {
    pub(crate) pods: Pods,
    pub(crate) max_pods: Option<u32>,
    pub(crate) available_memory: u64,
    pub(crate) min_free_memory: Option<u64>,
    pub(crate) can_up: bool,
    pub(crate) reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Refused {
    pub(crate) limit: &'static str,
    pub(crate) threshold: u64,
    pub(crate) actual: u64,
    pub(crate) pods: Option<Pods>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pods_error: Option<String>,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unit = if self.limit == "min_free_memory" {
            " bytes"
        } else {
            ""
        };
        write!(
            f,
            "cannot start a new pod: {} = {}{unit}, current: {}{unit}",
            self.limit, self.threshold, self.actual
        )?;
        if let Some(pods) = &self.pods {
            for (id, path) in pods {
                write!(f, "\n  {id} ({})", path.display())?;
            }
        }
        if let Some(error) = &self.pods_error {
            write!(f, "\npod list unavailable: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Refused {}

fn hit(config: &Config, count: usize, available: Option<u64>) -> Option<(&'static str, u64, u64)> {
    if let Some(max) = config.max_pods
        && count >= max as usize
    {
        return Some(("max_pods", max.into(), count as u64));
    }
    let min = config.min_free_memory?.0;
    let bytes = available?;
    (bytes < min).then_some(("min_free_memory", min, bytes))
}

pub(crate) fn usage(store: &Store, config: &Config) -> Result<Usage> {
    let registry = Registry::lock(store)?;
    let pods = registry.active(store)?;
    let available_memory = memory::available()?;
    let reason = hit(config, pods.len(), Some(available_memory)).map(|hit| hit.0);
    Ok(Usage {
        pods,
        max_pods: config.max_pods,
        available_memory,
        min_free_memory: config.min_free_memory.map(|m| m.0),
        can_up: reason.is_none(),
        reason,
    })
}

/// The caller holds its pod lock until after this handle closes. Rust opens files non-inheritable.
pub(crate) fn reserve(
    store: &Store,
    id: &str,
    root: &Path,
    config: &Config,
) -> Result<Reservation> {
    let registry = Registry::lock(store)?;
    registry.check(store, config, memory::available)?;
    let path = registry.dir.join(id);
    ensure!(registry.probe(id)?.is_none(), "already reserved: {id}");
    let record = Record {
        branchpod_reservation: 1,
        id: id.into(),
        worktree: root.into(),
    };
    let slot = record
        .publish(&path)
        .with_context(|| format!("cannot reserve {id}"))?;
    registry.lock.unlock()?;
    Ok(Reservation {
        slot,
        registry,
        record,
    })
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Record {
    branchpod_reservation: u8,
    id: String,
    worktree: PathBuf,
}

impl Record {
    fn publish(&self, path: &Path) -> Result<File> {
        // Publish only a complete record. A crash before publication can leave a random
        // temporary name, never a partial reservation or a replacement for a foreign file.
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.as_file().sync_data()?;
        tmp.rewind()?;
        let slot = tmp.persist_noclobber(path)?;
        ensure!(
            fsutil::file_identity(&slot)? == fsutil::identity(path)?,
            "reservation replaced during publication"
        );
        // Shared so the scanner can still read the path on Windows.
        slot.try_lock_shared()?;
        Ok(slot)
    }

    fn read(mut slot: &File, id: &str) -> Result<Self> {
        let mut bytes = Vec::new();
        slot.read_to_end(&mut bytes)?;
        // Derived struct deserializers also accept positional arrays. Those are not ours.
        ensure!(bytes.starts_with(b"{"), "invalid reservation for {id}");
        let record: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid reservation for {id}"))?;
        ensure!(
            record.branchpod_reservation == 1
                && record.id == id
                && record.worktree.is_absolute()
                && pod::pod_id(&record.worktree) == id,
            "invalid reservation identity for {id}"
        );
        Ok(record)
    }
}

#[derive(Debug)]
pub(crate) struct Reservation {
    slot: File,
    registry: Registry,
    record: Record,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Never wait on cleanup. A later scan can sweep a stale file, just as after a crash.
        if self.registry.lock.try_lock().is_ok()
            && Record::read(&self.slot, &self.record.id).is_ok_and(|record| record == self.record)
        {
            let _ = self.registry.remove(&self.record.id, &self.slot);
        }
    }
}

#[derive(Debug)]
struct Registry {
    lock: File,
    dir: PathBuf,
}

impl Registry {
    fn lock(store: &Store) -> Result<Self> {
        let dir = store.home().join("reservations");
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "not a reservation directory: {}",
            dir.display()
        );
        let path = store.home().join("admission.lock");
        let lock = fsutil::open_regular(&path, OpenOptions::new().create(true).write(true))?;
        // An alias of the pod lock we already hold would deadlock this process.
        ensure!(
            fsutil::single_link(&path, &lock.metadata()?)?,
            "admission.lock has multiple links"
        );
        tracing::info_span!("lock", registry = "admission")
            .in_scope(|| lock.lock())
            .context("cannot lock the admission registry")?;
        // tempfile publishes via Win32 directly, without std's long-path conversion.
        // Canonicalize only this existing directory, after rejecting redirected entries.
        #[cfg(windows)]
        let dir = fs::canonicalize(dir)?;
        Ok(Self { lock, dir })
    }

    fn check(
        &self,
        store: &Store,
        config: &Config,
        measure: impl FnOnce() -> Result<u64>,
    ) -> Result<()> {
        let measured = config.min_free_memory.map(|_| measure()).transpose();
        // The pod limit takes precedence even if the OS could not report memory.
        let available = measured.as_ref().ok().copied().flatten();
        let low_memory = config
            .min_free_memory
            .zip(available)
            .filter(|(min, bytes)| *bytes < min.0);
        if config.max_pods.is_some() || low_memory.is_some() {
            let pods = match self.active(store) {
                Ok(pods) => pods,
                Err(error) => {
                    // A failed diagnostic scan cannot undo a known refusal. Otherwise fail closed.
                    let Some((min, actual)) = low_memory else {
                        return Err(error);
                    };
                    return Err(Refused {
                        limit: "min_free_memory",
                        threshold: min.0,
                        actual,
                        pods: None,
                        pods_error: Some(format!("{error:#}")),
                    }
                    .into());
                }
            };
            if let Some((limit, threshold, actual)) = hit(config, pods.len(), available) {
                return Err(Refused {
                    limit,
                    threshold,
                    actual,
                    pods: Some(pods),
                    pods_error: None,
                }
                .into());
            }
        }
        measured?;
        Ok(())
    }

    // Keep the verified file open through removal so its identity cannot be recycled.
    fn remove(&self, id: &str, slot: &File) -> Result<()> {
        let path = self.dir.join(id);
        ensure!(
            self.dir.symlink_metadata()?.is_dir()
                && fsutil::file_identity(slot)? == fsutil::identity(&path)?,
            "reservation replaced for {id}"
        );
        fs::remove_file(path)?;
        Ok(())
    }

    fn probe(&self, id: &str) -> Result<Option<PathBuf>> {
        let path = self.dir.join(id);
        let slot = match fsutil::open_regular(&path, OpenOptions::new().read(true).write(true)) {
            Ok(slot) => slot,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", path.display())),
        };
        let record = Record::read(&slot, id)?;
        match slot.try_lock() {
            Ok(()) => {
                self.remove(id, &slot)?;
                Ok(None)
            }
            Err(TryLockError::WouldBlock) => Ok(Some(record.worktree)),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn active(&self, store: &Store) -> Result<Pods> {
        // Reservations first: one may end during the scan, but none can begin. If already
        // released, all of its ledger writes precede our read. Never take another pod lock.
        let mut pods = Pods::new();
        let entries = fs::read_dir(&self.dir)?.collect::<std::io::Result<Vec<_>>>()?;
        for entry in entries {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if pod::valid_id(&id)
                && let Some(path) = self.probe(&id)?
            {
                pods.insert(id, path);
            }
        }
        for id in gc::ids(store)? {
            if pods.contains_key(&id) {
                continue;
            }
            // down/gc move the ledger away only when clean, before removing metadata.
            // A torn final destroy leaves the resource counted. Other read errors fail closed.
            let meta = gc::read_meta(store, &id)?;
            if store
                .resources(&id)?
                .iter()
                .any(|r| r.status != Status::Destroyed)
            {
                let meta =
                    meta.with_context(|| format!("live ledger without pod.json for {id}"))?;
                pods.insert(id, meta.worktree);
            }
        }
        Ok(pods)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_never_waits_on_an_alias_of_the_pod_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let id = "test-12345678";
        let held = store.lock_pod(id, "up", |_| unreachable!()).unwrap();
        fs::hard_link(store.lock_path(id), store.home().join("admission.lock")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _ = tx.send(Registry::lock(&store));
            });
            let result = rx.recv_timeout(std::time::Duration::from_secs(10));
            drop(held);
            let err = result.expect("waited on the pod lock").unwrap_err();
            assert!(err.to_string().contains("multiple links"), "{err:#}");
        });
    }

    #[cfg(windows)]
    #[test]
    fn unlimited_admission_with_a_long_unprefixed_home() {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let home = base.join("a".repeat(150)).join("b".repeat(150));
        assert!(!home.to_string_lossy().starts_with(r"\\?\"));
        let store = Store::at(home);
        let root = base.join("work");
        let id = pod::pod_id(&root);
        let config = Config::parse("version=1").unwrap();
        let guard = reserve(&store, &id, &root, &config).unwrap();
        let path = store.home().join("reservations").join(id);
        assert!(path.is_file());
        drop(guard);
        assert!(!path.try_exists().unwrap());
    }

    #[test]
    fn a_full_registry_wins_over_a_memory_probe_error_but_a_free_slot_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let registry = Registry::lock(&store).unwrap();
        let mut config = Config::parse("version=1\nmax_pods=0\nmin_free_memory='1 MiB'").unwrap();
        let unavailable = || anyhow::bail!("memory unavailable");
        let err = registry.check(&store, &config, unavailable).unwrap_err();
        assert_eq!(err.downcast_ref::<Refused>().unwrap().limit, "max_pods");
        config.max_pods = Some(1);
        let err = registry.check(&store, &config, unavailable).unwrap_err();
        assert_eq!(err.to_string(), "memory unavailable");
    }

    #[test]
    fn collisions_are_not_reservations_or_targets_for_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let registry = Registry::lock(&store).unwrap();
        let root = dir.path().join("work");
        let id = pod::pod_id(&root);
        let path = registry.dir.join(&id);
        let record = Record {
            branchpod_reservation: 1,
            id: id.clone(),
            worktree: root.clone(),
        };
        for foreign in [
            serde_json::json!(root),
            serde_json::json!([1, id, root]),
            serde_json::json!({"branchpod_reservation":2, "id":id, "worktree":root}),
            serde_json::json!({"branchpod_reservation":1, "id":"another", "worktree":root}),
            serde_json::json!({"branchpod_reservation":1, "id":id, "worktree":dir.path()}),
        ] {
            let bytes = serde_json::to_vec(&foreign).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(registry.active(&store).is_err());
            assert!(record.publish(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        drop(registry);
        let config = Config::parse("version=1").unwrap();
        assert!(reserve(&store, &id, &root, &config).is_err());
        assert!(path.exists());
    }

    #[test]
    fn drop_does_not_remove_even_an_identical_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let root = dir.path().join("work");
        let id = pod::pod_id(&root);
        let config = Config::parse("version=1").unwrap();
        let guard = reserve(&store, &id, &root, &config).unwrap();
        let path = guard.registry.dir.join(&id);
        let bytes = fs::read(&path).unwrap();
        fs::rename(&path, dir.path().join("moved")).unwrap();
        fs::write(&path, &bytes).unwrap();
        drop(guard);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn memory_limit_is_inclusive() {
        let config = Config::parse("version=1\nmin_free_memory='1 MiB'").unwrap();
        let threshold = 1 << 20;
        assert_eq!(hit(&config, 0, Some(threshold)), None);
        assert_eq!(
            hit(&config, 0, Some(threshold - 1)),
            Some(("min_free_memory", threshold, threshold - 1))
        );
    }
}
