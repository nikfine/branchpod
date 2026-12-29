//! Write-ahead ledger of the resources created for one pod.
//!
//! An append-only JSON Lines file. The intent to create a resource is written (and flushed to
//! disk) before the resource is created, its identifying data after. A crash between the two
//! leaves a `pending` resource that teardown still visits, so partial creation is never invisible.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fsutil;

pub(crate) const LEDGER_VERSION: u32 = 2;

// A v1 reader must stop at the intent, before it can discard a recovery plan or pending ids.
// Keep unrelated entries readable by older clients.
fn entry_version(kind: Kind, event: &Event) -> u32 {
    let data = match event {
        Event::Intent { data }
        | Event::Created { data }
        | Event::Moved { data }
        | Event::Failed { data, .. } => data,
        Event::Destroyed => return 1,
    };
    if kind == Kind::Command && data.get("gc").is_some() {
        2
    } else {
        1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Git,
    File,
    Port,
    Command,
    Service,
    /// The pod's supervisor process, which runs its services.
    Supervisor,
}

impl Kind {
    /// The name used in the ledger and in output.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::Git => "git",
            Kind::File => "file",
            Kind::Port => "port",
            Kind::Command => "command",
            Kind::Service => "service",
            Kind::Supervisor => "supervisor",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // pad, not write_str: honours width and alignment ({:<8}) in tables.
        f.pad(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub(crate) enum Event {
    /// About to create the resource. `data` holds what teardown needs to undo a creation that
    /// was interrupted (the planned path, for example).
    Intent {
        #[serde(default, skip_serializing_if = "Value::is_null")]
        data: Value,
    },
    /// Created; `data` holds whatever teardown needs (path, port, captured id, pid).
    Created {
        #[serde(default)]
        data: Value,
    },
    /// Teardown is about to move the resource (a directory renamed to a trash name before it is
    /// deleted): `data` replaces the recorded data and names the new location, so an interruption at
    /// any point is finished from the ledger. Also checkpoints command gc progress (the ids
    /// still to destroy). Status and order are unchanged.
    Moved { data: Value },
    /// Released by teardown or gc.
    Destroyed,
    /// Creation or teardown failed; the resource may exist partially. `data`, if there is any,
    /// replaces the recorded data: what a failed creation told about the resource.
    Failed {
        error: String,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        data: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(crate) v: u32,
    pub(crate) ts_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) run_id: Option<String>,
    /// `gc` on what it records of a teardown, for `bp events`: afterwards nothing else tells it from
    /// a `bp down`. Older versions ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) by: Option<String>,
    pub(crate) kind: Kind,
    pub(crate) name: String,
    #[serde(flatten)]
    pub(crate) event: Event,
}

const GC: &str = "gc";

impl Entry {
    pub(crate) fn is_by_gc(&self) -> bool {
        self.by.as_deref() == Some(GC)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    /// Intent recorded, creation not confirmed: may or may not exist.
    Pending,
    Live,
    /// A step failed; may exist partially.
    Failed,
    Destroyed,
}

impl Status {
    /// The name used in output.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Live => "live",
            Status::Failed => "failed",
            Status::Destroyed => "destroyed",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // pad, not write_str: honours width and alignment ({:<8}) in tables.
        f.pad(self.as_str())
    }
}

/// Not `Serialize`: `--json` shows a part of it ([`crate::report::Resource`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResourceState {
    pub(crate) kind: Kind,
    pub(crate) name: String,
    pub(crate) status: Status,
    pub(crate) data: Value,
    pub(crate) error: Option<String>,
}

pub(crate) struct Ledger {
    path: PathBuf,
    file: File,
    by: Option<&'static str>,
}

#[cfg(test)]
impl Event {
    /// An intent without data.
    pub(crate) fn intent() -> Event {
        Event::Intent { data: Value::Null }
    }

    /// A failure that told nothing about the resource.
    pub(crate) fn failed(error: &str) -> Event {
        Event::Failed {
            error: error.to_owned(),
            data: Value::Null,
        }
    }
}

impl Ledger {
    pub(crate) fn open(path: &Path) -> Result<Ledger> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        // It holds the output of commands, which may be secret.
        fsutil::owner_only(&mut options);
        let file = options
            .open(path)
            .with_context(|| format!("cannot open ledger {}", path.display()))?;
        // Also one that an older `bp` created. A file system without permissions may refuse.
        #[cfg(unix)]
        let _ = file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
        let ledger = Ledger {
            path: path.to_path_buf(),
            file,
            by: None,
        };
        ledger.repair_torn_tail()?;
        Ok(ledger)
    }

    /// What is recorded from now on is the work of `bp gc`.
    pub(crate) fn by_gc(&mut self) {
        self.by = Some(GC);
    }

    pub(crate) fn record(&mut self, kind: Kind, name: &str, event: Event) -> Result<()> {
        let entry = Entry {
            v: entry_version(kind, &event),
            ts_ms: now_ms(),
            run_id: crate::runlog::id(),
            by: self.by.map(str::to_owned),
            kind,
            name: name.to_owned(),
            event,
        };
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        self.file
            .write_all(&line)
            .and_then(|()| self.file.sync_data())
            .with_context(|| format!("cannot write ledger {}", self.path.display()))?;
        crate::runlog::record(&entry);
        Ok(())
    }

    /// A crash mid-write can leave a last line without its newline. Terminate it so the next
    /// record starts on a fresh line; `read` skips the torn fragment.
    fn repair_torn_tail(&self) -> Result<()> {
        let bytes = fs::read(&self.path)?;
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            // Do not turn a partial UTF-8 character into corruption in the middle of
            // the file when appending the newline. Only remove its incomplete bytes.
            let tail = bytes.rsplit(|b| *b == b'\n').next().unwrap();
            let valid = line_text(tail)?.len();
            if valid < tail.len() {
                // The append-only handle cannot truncate on Windows.
                let file = fsutil::open_regular(&self.path, OpenOptions::new().write(true))?;
                ensure!(
                    fsutil::file_identity(&file)? == fsutil::file_identity(&self.file)?,
                    "ledger replaced during repair"
                );
                file.set_len((bytes.len() - tail.len() + valid) as u64)?;
            }
            (&self.file).write_all(b"\n")?;
            self.file.sync_data()?;
        }
        Ok(())
    }
}

/// Accept a partial code point only at EOF inside an unfinished JSON string. `read_until`
/// retains the newline, so even an incomplete character just before it is a hard error.
fn line_text(bytes: &[u8]) -> Result<&str> {
    match std::str::from_utf8(bytes) {
        Ok(line) => Ok(line),
        Err(e) if e.error_len().is_none() => {
            let prefix = std::str::from_utf8(&bytes[..e.valid_up_to()])?;
            // A non-ASCII character can only occur inside a string. A plain letter must
            // therefore still leave a syntactically valid but incomplete JSON prefix.
            ensure!(
                serde_json::from_str::<Value>(&format!("{prefix}x")).is_err_and(|e| e.is_eof()),
                "invalid UTF-8 at end of ledger entry"
            );
            Ok(prefix)
        }
        Err(e) => Err(e.into()),
    }
}

/// Skip incomplete JSON from a torn write, never a complete but incompatible record.
pub(crate) fn read(path: &Path) -> Result<Vec<Entry>> {
    read_version(path, LEDGER_VERSION)
}

fn read_version(path: &Path, max_version: u32) -> Result<Vec<Entry>> {
    let file = match fsutil::open_regular(path, OpenOptions::new().read(true)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot open ledger {}", path.display())),
    };
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    let mut entries = Vec::new();
    for i in 0.. {
        bytes.clear();
        if reader.read_until(b'\n', &mut bytes)? == 0 {
            break;
        }
        let line = line_text(&bytes)
            .with_context(|| format!("{}:{}: corrupt ledger entry", path.display(), i + 1))?;
        // Strip the delimiter only after validating UTF-8. An earlier repair can have
        // inserted it in the middle of an unfinished JSON string.
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Entry>(line) {
            Ok(entry) if entry.v > max_version => bail!(
                "{}:{}: written by a newer branchpod (ledger v{})",
                path.display(),
                i + 1,
                entry.v
            ),
            Ok(entry) if entry.v == 2 && entry_version(entry.kind, &entry.event) != 2 => bail!(
                "{}:{}: invalid ledger v2 command plan",
                path.display(),
                i + 1
            ),
            Ok(entry) => entries.push(entry),
            // An earlier `open` may have terminated a fragment. Check the JSON itself:
            // Entry can fail on a field before reaching the end of the line.
            Err(_) if serde_json::from_str::<Value>(line).is_err_and(|e| e.is_eof()) => continue,
            Err(e) => bail!("{}:{}: corrupt ledger entry: {e}", path.display(), i + 1),
        }
    }
    Ok(entries)
}

/// Folds entries into the current state of each resource, ordered by its latest intent.
/// Teardown visits every non-destroyed resource in reverse of this order.
pub(crate) fn state(entries: &[Entry]) -> Vec<ResourceState> {
    let mut resources: Vec<ResourceState> = Vec::new();
    for entry in entries {
        let pos = resources
            .iter()
            .position(|r| r.kind == entry.kind && r.name == entry.name);
        match (&entry.event, pos) {
            (Event::Intent { data }, pos) => {
                if let Some(pos) = pos {
                    resources.remove(pos);
                }
                resources.push(ResourceState {
                    kind: entry.kind,
                    name: entry.name.clone(),
                    status: Status::Pending,
                    data: data.clone(),
                    error: None,
                });
            }
            (Event::Created { data }, Some(pos)) => {
                let r = &mut resources[pos];
                r.status = Status::Live;
                r.data = data.clone();
                r.error = None;
            }
            (Event::Moved { data }, Some(pos)) => resources[pos].data = data.clone(),
            (Event::Destroyed, Some(pos)) => {
                resources[pos].status = Status::Destroyed;
                resources[pos].error = None;
            }
            (Event::Failed { error, data }, Some(pos)) => {
                let r = &mut resources[pos];
                r.status = Status::Failed;
                r.error = Some(error.clone());
                if !data.is_null() {
                    r.data = data.clone();
                }
            }
            // An event without a preceding intent can only come from a damaged file; keep it
            // visible rather than drop it.
            (event, None) => resources.push(ResourceState {
                kind: entry.kind,
                name: entry.name.clone(),
                status: match event {
                    Event::Destroyed => Status::Destroyed,
                    Event::Created { .. } => Status::Live,
                    _ => Status::Failed,
                },
                data: match event {
                    Event::Created { data }
                    | Event::Moved { data }
                    | Event::Failed { data, .. } => data.clone(),
                    _ => Value::Null,
                },
                error: match event {
                    Event::Failed { error, .. } => Some(error.clone()),
                    _ => None,
                },
            }),
        }
    }
    resources
}

/// Now, in milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn records_and_folds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pod").join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        ledger.record(Kind::Port, "web", Event::intent()).unwrap();
        ledger
            .record(
                Kind::Port,
                "web",
                Event::Created {
                    data: json!({"port": 8003}),
                },
            )
            .unwrap();
        ledger
            .record(Kind::Command, "app", Event::intent())
            .unwrap();
        ledger.record(Kind::File, ".env", Event::intent()).unwrap();
        ledger
            .record(Kind::File, ".env", Event::failed("denied"))
            .unwrap();
        drop(ledger);

        let s = state(&read(&path).unwrap());
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].kind, s[0].status), (Kind::Port, Status::Live));
        assert_eq!(s[0].data, json!({"port": 8003}));
        assert_eq!((s[1].kind, s[1].status), (Kind::Command, Status::Pending));
        assert_eq!(s[2].status, Status::Failed);
        assert_eq!(s[2].error.as_deref(), Some("denied"));
    }

    #[test]
    fn intent_data_survives_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        let planned = json!({"path": "/wt/.env"});
        ledger
            .record(
                Kind::File,
                ".env",
                Event::Intent {
                    data: planned.clone(),
                },
            )
            .unwrap();
        ledger
            .record(Kind::File, ".env", Event::failed("disk full"))
            .unwrap();

        let s = state(&read(&path).unwrap());
        assert_eq!(s[0].status, Status::Failed);
        assert_eq!(s[0].data, planned);
        // An event without data is written exactly as before.
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"data\":null"), "{text}");

        // A failure that told more; one of `bp down` later does not undo that.
        let known = json!({"path": "/wt/.env", "more": 1});
        let failed = Event::Failed {
            error: "x".into(),
            data: known.clone(),
        };
        ledger.record(Kind::File, ".env", failed).unwrap();
        ledger
            .record(Kind::File, ".env", Event::failed("y"))
            .unwrap();
        let s = state(&read(&path).unwrap());
        assert_eq!((&s[0].data, s[0].error.as_deref()), (&known, Some("y")));
    }

    #[test]
    fn recreation_moves_resource_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        for (kind, name) in [(Kind::Port, "web"), (Kind::Service, "vite")] {
            ledger.record(kind, name, Event::intent()).unwrap();
            ledger
                .record(kind, name, Event::Created { data: Value::Null })
                .unwrap();
        }
        ledger.record(Kind::Port, "web", Event::Destroyed).unwrap();
        ledger.record(Kind::Port, "web", Event::intent()).unwrap();
        drop(ledger);

        let s = state(&read(&path).unwrap());
        assert_eq!(
            s.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["vite", "web"]
        );
        assert_eq!(s[1].status, Status::Pending);
    }

    #[test]
    fn moved_replaces_data_and_keeps_status_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        for name in ["vendor", "web"] {
            ledger.record(Kind::File, name, Event::intent()).unwrap();
            ledger
                .record(Kind::File, name, Event::Created { data: json!({}) })
                .unwrap();
        }
        let trash = json!({"path": "/wt/vendor.bp-trash-1"});
        ledger
            .record(
                Kind::File,
                "vendor",
                Event::Moved {
                    data: trash.clone(),
                },
            )
            .unwrap();
        drop(ledger);

        let s = state(&read(&path).unwrap());
        assert_eq!((s[0].name.as_str(), s[0].status), ("vendor", Status::Live));
        assert_eq!(s[0].data, trash);
    }

    #[test]
    fn torn_last_line_is_skipped_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        ledger.record(Kind::Port, "web", Event::intent()).unwrap();
        drop(ledger);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"v":1,"ts_ms":1,"kind":"po"#).unwrap();
        drop(f);

        assert_eq!(read(&path).unwrap().len(), 1);

        let mut ledger = Ledger::open(&path).unwrap();
        ledger
            .record(Kind::Service, "vite", Event::intent())
            .unwrap();
        drop(ledger);
        let s = state(&read(&path).unwrap());
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].name, "vite");
    }

    #[test]
    fn only_a_partial_utf8_character_in_an_unfinished_final_string_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        ledger.record(Kind::Port, "web", Event::intent()).unwrap();
        drop(ledger);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"name\":\"caf\xc3");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(read(&path).unwrap().len(), 1);
        let mut ledger = Ledger::open(&path).unwrap();
        ledger.record(Kind::Port, "other", Event::intent()).unwrap();
        drop(ledger);
        assert_eq!(read(&path).unwrap().len(), 2);
        for bad in [
            b"{\"name\":\"caf\xc3\n".as_slice(),
            b"{\"name\":\"caf\xff",
            b"{}\xc3",
            b"{\"name\":\xc3",
            b"{\"name\":\"\xc3!\"}",
        ] {
            fs::write(&path, bad).unwrap();
            assert!(read(&path).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn corruption_in_the_middle_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        fs::write(
            &path,
            "{\"v\":1,\"ts_ms\":1,\"kind\":\"port\",\"name\":\"a\",\"op\":\"intent\"}\n\
             {\"v\":1,\"ts_ms\":1,\"kind\":\"bogus\",\"name\":\"a\",\"op\":\"intent\"}\n\
             {\"v\":1,\"ts_ms\":1,\"kind\":\"port\",\"name\":\"b\",\"op\":\"intent\"}\n",
        )
        .unwrap();
        assert!(read(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        drop(Ledger::open(&path).unwrap());
        assert_eq!(mode(), 0o600);
        // From an older `bp`.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        drop(Ledger::open(&path).unwrap());
        assert_eq!(mode(), 0o600);
    }

    #[test]
    fn names_line_up_in_tables() {
        assert_eq!(format!("{:<8}|", Kind::Port), "port    |");
        assert_eq!(format!("{:>9}|", Status::Live), "     live|");
    }

    #[test]
    fn only_label_plans_require_v2_and_old_readers_stop_at_the_intent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        let mut ledger = Ledger::open(&path).unwrap();
        ledger
            .record(
                Kind::Command,
                "old",
                Event::Intent {
                    data: json!({"create":["create"]}),
                },
            )
            .unwrap();
        assert_eq!(read_version(&path, 1).unwrap()[0].v, 1);
        let data = json!({"gc":{"pending":"initial"}});
        ledger
            .record(Kind::Command, "app", Event::Intent { data: data.clone() })
            .unwrap();
        assert!(
            read_version(&path, 1)
                .unwrap_err()
                .to_string()
                .contains("ledger v2")
        );
        ledger
            .record(Kind::Command, "app", Event::Created { data })
            .unwrap();
        ledger
            .record(
                Kind::Command,
                "app",
                Event::Moved {
                    data: json!({"gc":{"pending":{"remaining":["later"]}}}),
                },
            )
            .unwrap();
        ledger
            .record(Kind::Command, "app", Event::failed("interrupted"))
            .unwrap();
        let entries = read(&path).unwrap();
        assert_eq!(
            entries.iter().map(|e| e.v).collect::<Vec<_>>(),
            [1, 2, 2, 2, 1]
        );
        assert_eq!(
            state(&entries)[1].data["gc"]["pending"]["remaining"],
            json!(["later"])
        );
        assert!(read_version(&path, 1).is_err());
    }

    #[test]
    fn newer_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.jsonl");
        fs::write(
            &path,
            "{\"v\":3,\"ts_ms\":1,\"kind\":\"port\",\"name\":\"a\",\"op\":\"intent\"}\n",
        )
        .unwrap();
        assert!(read(&path).is_err());
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("none.jsonl")).unwrap().is_empty());
    }
}
