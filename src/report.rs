//! What `--json` prints: the parts of the documents, and the codes of errors.
//!
//! Public API, described in `docs/commands.md`. Everything here is listed field by field: what `bp`
//! records for itself must not become public because somebody added it to a record.

use std::fmt;
use std::path::Path;

use serde::{Serialize, Serializer};
use serde_json::{Value, json};

use crate::down::{self, Step};
use crate::files::EntryType;
use crate::ledger::{Kind, ResourceState, Status};
use crate::mark::{self, OtherHome};
use crate::pod::{PodMeta, Unfinished};
use crate::proc::ProcId;
use crate::{commands, config, files, ports, resume, services, supervisor, up, worktree};

/// Version of the documents. Removing or changing a field takes a new one; a new field or value does
/// not.
pub(crate) const SCHEMA: u32 = 1;

/// Tells the caller of a command that failed what to do next. Where that is the same, so is the code:
/// the message has the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Code {
    /// Pass another path: also where the main checkout will not do.
    NotAWorktree,
    /// The project does not use `bp`.
    NoConfig,
    ConfigInvalid,
    LimitReached,
    /// `up` refused, and nothing was created: `down`, then `up`.
    DownFirst,
    /// `up` or a teardown refused, and nothing was touched: use the home that has the pod.
    OtherHome,
    /// `up` stopped midway: fix the cause, then `down`, then `up`.
    Incomplete,
    /// Read the message.
    Failed,
}

impl Code {
    pub(crate) fn of(error: &anyhow::Error) -> Code {
        if error.is::<up::Failed>() {
            Code::Incomplete
        } else if error.is::<crate::admission::Refused>() {
            Code::LimitReached
        } else if error.is::<resume::DownFirst>() {
            Code::DownFirst
        } else if error.is::<OtherHome>() {
            Code::OtherHome
        } else if error.is::<worktree::NotAWorktree>() {
            Code::NotAWorktree
        } else if error.is::<config::Missing>() {
            Code::NoConfig
        } else if error.is::<config::Invalid>() {
            Code::ConfigInvalid
        } else {
            Code::Failed
        }
    }
}

/// What goes before the advice to run `bp down`.
pub(crate) fn caution(text: Option<impl fmt::Display>) -> String {
    text.map(|text| format!("{text}\n")).unwrap_or_default()
}

/// The `error` of a document.
#[derive(Debug, Serialize)]
pub(crate) struct Failure {
    pub(crate) code: Code,
    pub(crate) message: String,
    /// What to do next, one step per line, in the words of stderr.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hint: Option<String>,
}

impl Failure {
    pub(crate) fn new(error: &anyhow::Error) -> Failure {
        Failure {
            code: Code::of(error),
            // Without the resources that the text lists: the document has them.
            message: if let Some(failed) = error.downcast_ref::<up::Failed>() {
                format!("{:#}", failed.error)
            } else if let Some(resume::DownFirst {
                reason,
                listing: Some(_),
                ..
            }) = error.downcast_ref()
            {
                reason.clone()
            } else {
                format!("{error:#}")
            },
            hint: if error.is::<mark::Unread>() {
                let hint = "fix the cause and run it again: without the mark it cannot be told whether the \
                            containers are those of a pod in another branchpod home";
                Some(hint.to_owned())
            } else {
                error.downcast_ref().and_then(stale)
            },
        }
    }

    /// Of an `up` of the worktree `root`.
    pub(crate) fn of_up(error: &anyhow::Error, root: &Path) -> Failure {
        let failure = Failure::new(error);
        let path = up::quote(root);
        // Two commands, not `a && b`, which not every shell has.
        let again = format!("and then run it again: branchpod up {path}");
        let hint = match failure.code {
            Code::LimitReached => {
                format!("free capacity or take an unused pod down: branchpod down <path>\n{again}")
            }
            Code::DownFirst => {
                let refusal = error.downcast_ref::<resume::DownFirst>();
                let cost = match refusal {
                    Some(refusal) if refusal.config_changed => {
                        " (this deletes edited copies and whatever its commands created)"
                    }
                    _ => "",
                };
                let caution = caution(refusal.and_then(|refusal| refusal.caution.as_ref()));
                format!("{caution}take the pod down first{cost}: branchpod down {path}\n{again}")
            }
            Code::OtherHome => {
                // No `branchpod down` to copy: it would run with the home that is set now.
                let other = error.downcast_ref::<OtherHome>();
                let home = other.map(|o| up::quote(&o.home)).unwrap_or_default();
                if other.is_some_and(|other| other.found.is_ok()) {
                    let caution = caution(other.and_then(|other| other.caution));
                    format!(
                        "to use that pod, set BRANCHPOD_HOME to {home} and run it again\n\
                         {caution}for a pod in this home instead, first take that one down with \
                         BRANCHPOD_HOME set like that (this deletes edited copies and whatever its commands created)"
                    )
                } else {
                    format!(
                        "if that home still exists, use it from where it can be read, with BRANCHPOD_HOME \
                         set to {home}\n\
                         if it is gone for good, make a new pod here: branchpod up --replace-mark {path}"
                    )
                }
            }
            Code::Incomplete => {
                let failed = error.downcast_ref::<up::Failed>();
                let caution = caution(failed.and_then(|failed| failed.caution.as_ref()));
                let cause = match failed {
                    Some(failed) if failed.error.is::<supervisor::Denied>() => format!(
                        "run both commands {}: first take the pod down",
                        supervisor::ELSEWHERE
                    ),
                    _ => "fix the cause and take the pod down".to_owned(),
                };
                format!("{caution}{cause}: branchpod down {path}\n{again}")
            }
            // Running it again here would change nothing in these two cases.
            Code::NotAWorktree => "pass the path of a linked worktree instead".to_owned(),
            Code::NoConfig => "nothing to do, unless this project should use branchpod".to_owned(),
            Code::Failed if error.is::<supervisor::Denied>() => format!(
                "run it again {}: branchpod up {path}",
                supervisor::ELSEWHERE
            ),
            Code::ConfigInvalid | Code::Failed => match error.downcast_ref::<resume::Hangs>() {
                Some(hangs) => format!("{}\n{again}", hangs.way_out),
                None => format!("fix the cause and run it again: branchpod up {path}"),
            },
        };
        Failure {
            hint: Some(hint),
            ..failure
        }
    }
}

/// What to do about a pod of this home that is not taken down because of the other one. `None` if that
/// was not about to be done.
pub(crate) fn stale(other: &OtherHome) -> Option<String> {
    let root = other.stale.as_ref()?;
    let (home, path) = (up::quote(&other.home), up::quote(root));
    let earlier = match other.caution {
        // Not certain: 0.4.0 does not keep the caution.
        None => "it is probably of an earlier worktree, and ",
        Some(_) => "",
    };
    let caution = caution(other.caution);
    // Here as well no `branchpod down` to copy.
    let left = format!(
        "leave the pod of this home as it is: {earlier}its teardown could remove the containers of the \
         other pod\n\
         {caution}once that one was taken down, with BRANCHPOD_HOME set to {home}, the pod of this home \
         can be, too"
    );
    Some(if other.found.is_ok() {
        left
    } else if root.exists() {
        format!(
            "{left}\nif that home is gone for good, take its mark away first: \
             branchpod up --replace-mark {path}"
        )
    } else {
        format!(
            "{left}\nif that home is gone for good, take its mark away first: \
             run `git worktree prune` in the repository"
        )
    })
}

/// The `pod` of a document.
#[derive(Debug, Serialize)]
pub(crate) struct Pod<'a> {
    pub(crate) id: &'a str,
    #[serde(serialize_with = "lossy")]
    pub(crate) worktree: &'a Path,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "lossy_option"
    )]
    pub(crate) main_checkout: Option<&'a Path>,
    /// Only `status` and `events` tell it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unfinished: Option<Unfinished>,
}

impl<'a> Pod<'a> {
    pub(crate) fn new(meta: &'a PodMeta) -> Pod<'a> {
        Pod {
            id: &meta.id,
            worktree: &meta.worktree,
            main_checkout: meta.main_checkout.as_deref(),
            unfinished: None,
        }
    }
}

/// A path that is not valid Unicode is shown as well as it can be: a document is printed after the
/// work is done, and must not fail.
pub(crate) fn lossy<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

fn lossy_option<S: Serializer>(path: &Option<&Path>, serializer: S) -> Result<S::Ok, S::Error> {
    path.map(Path::to_string_lossy).serialize(serializer)
}

/// One of the `resources` of `up` and `status`.
#[derive(Debug, Serialize)]
pub(crate) struct Resource<'a> {
    kind: Kind,
    name: &'a str,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

impl<'a> Resource<'a> {
    pub(crate) fn new(resource: &'a ResourceState) -> Resource<'a> {
        Resource {
            kind: resource.kind,
            name: &resource.name,
            status: resource.status,
            data: data(resource),
            error: resource.error.as_deref(),
        }
    }
}

/// For a field that is a [`ResourceState`], which has no public form of its own.
pub(crate) fn resource<S: Serializer>(
    resource: &ResourceState,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    Resource::new(resource).serialize(serializer)
}

/// What a caller can use of the record. `None` if there is none, or it cannot be read.
fn data(resource: &ResourceState) -> Option<Value> {
    #[derive(Serialize)]
    struct File<'a> {
        #[serde(serialize_with = "lossy")]
        path: &'a Path,
        r#type: EntryType,
    }
    #[derive(Serialize)]
    struct Command {
        #[serde(skip_serializing_if = "Option::is_none")]
        stdout: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        file: Option<String>,
    }
    #[derive(Serialize)]
    struct Process {
        pid: u32,
    }
    #[derive(Serialize)]
    struct Running<'a> {
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "lossy_option"
        )]
        log: Option<&'a Path>,
        #[serde(skip_serializing_if = "Option::is_none")]
        process: Option<Process>,
    }
    let process = |p: ProcId| Process { pid: p.pid };

    match resource.kind {
        Kind::Port => {
            let record: ports::Record = down::data(resource).ok()?;
            Some(json!({ "port": record.port }))
        }
        Kind::File => {
            let record: files::Record = down::data(resource).ok()?;
            serde_json::to_value(File {
                path: &record.path,
                r#type: record.entry,
            })
            .ok()
        }
        Kind::Command => {
            let record: commands::Record = down::data(resource).ok()?;
            serde_json::to_value(Command {
                stdout: record.stdout,
                file: record.file,
            })
            .ok()
        }
        Kind::Service => {
            let record: services::Record = down::data(resource).ok()?;
            serde_json::to_value(Running {
                log: record.log.as_deref(),
                process: record.process.map(process),
            })
            .ok()
        }
        Kind::Supervisor => {
            let record: supervisor::Record = down::data(resource).ok()?;
            serde_json::to_value(Running {
                log: None,
                process: record.process.map(process),
            })
            .ok()
        }
        Kind::Git => None,
    }
}

/// One of the `resources` of `down`.
#[derive(Debug, Serialize)]
pub(crate) struct Undone<'a> {
    kind: Kind,
    name: &'a str,
    outcome: &'static str,
    /// Why it is left.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    /// What to look at, although it is not left.
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<&'a str>,
}

impl<'a> Undone<'a> {
    pub(crate) fn new(step: &'a Step) -> Undone<'a> {
        Undone {
            kind: step.kind,
            name: &step.name,
            outcome: step.outcome(),
            error: step.error.as_deref(),
            notice: step.notice,
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;

    fn shown(kind: Kind, data: Value) -> Value {
        let resource = ResourceState {
            kind,
            name: "x".into(),
            status: Status::Live,
            data,
            error: None,
        };
        serde_json::to_value(Resource::new(&resource)).unwrap()
    }

    /// The whole object each time: a field more is public, and cannot be taken back.
    #[test]
    fn a_port_shows_its_number() {
        assert_eq!(
            shown(Kind::Port, json!({ "port": 8003, "later": 1 })),
            json!({ "kind": "port", "name": "x", "status": "live", "data": { "port": 8003 } })
        );
    }

    #[test]
    fn a_file_shows_where_it_is() {
        let record = json!({
            "root": "/wt", "path": "/wt/a/.env", "type": "file", "created_dirs": ["/wt/a"],
            "cloned": true, "trash": "/wt/t", "fingerprint": { "size": 3 }, "saved": ["/s"],
        });
        assert_eq!(
            shown(Kind::File, record),
            json!({
                "kind": "file", "name": "x", "status": "live",
                "data": { "path": "/wt/a/.env", "type": "file" },
            })
        );
    }

    #[test]
    fn a_command_shows_its_output() {
        let record = json!({
            "create": ["run", "s3cr3t"], "stdout": "abc", "destroy": ["rm", "s3cr3t"],
            "destroy_unresolved": ["rm"],
        });
        assert_eq!(
            shown(Kind::Command, record),
            json!({ "kind": "command", "name": "x", "status": "live", "data": { "stdout": "abc" } })
        );
        assert_eq!(
            shown(Kind::Command, json!({ "create": ["x"], "file": "/out" }))["data"],
            json!({ "file": "/out" })
        );
    }

    #[test]
    fn a_service_shows_its_log_and_pid() {
        let record = json!({
            "run": ["web", "s3cr3t"], "cwd": "/wt", "log": "/web.log",
            "process": { "pid": 7, "start": 1 }, "boot": "b",
        });
        assert_eq!(
            shown(Kind::Service, record),
            json!({
                "kind": "service", "name": "x", "status": "live",
                "data": { "log": "/web.log", "process": { "pid": 7 } },
            })
        );
    }

    #[test]
    fn a_supervisor_shows_its_pid() {
        let record = json!({ "endpoint": "/run/x.sock", "process": { "pid": 7, "start": 1 } });
        assert_eq!(
            shown(Kind::Supervisor, record),
            json!({
                "kind": "supervisor", "name": "x", "status": "live",
                "data": { "process": { "pid": 7 } },
            })
        );
    }

    #[test]
    fn a_record_that_cannot_be_read_is_left_out() {
        for data in [Value::Null, json!({ "secret": 1 })] {
            assert!(shown(Kind::File, data).get("data").is_none());
        }
    }

    /// Also below the context that is added on the way.
    #[test]
    fn every_code_has_its_own_error() {
        let failed = up::Failed {
            error: anyhow!("boom"),
            pod: "p".into(),
            recorded: None,
            caution: None,
        };
        for (error, code, name) in [
            (anyhow!("x"), Code::Failed, "failed"),
            (
                worktree::NotAWorktree("x".into()).into(),
                Code::NotAWorktree,
                "not_a_worktree",
            ),
            (
                config::Missing("x".into()).into(),
                Code::NoConfig,
                "no_config",
            ),
            (
                anyhow!("cause").context(config::Invalid("x".into())),
                Code::ConfigInvalid,
                "config_invalid",
            ),
            (resume::down_first("x"), Code::DownFirst, "down_first"),
            (failed.into(), Code::Incomplete, "incomplete"),
        ] {
            let error = error.context("more");
            assert_eq!(Code::of(&error), code, "{error:#}");
            assert_eq!(json!(code), name);
        }
    }

    #[test]
    fn the_hint_of_up_fits_the_code() {
        let root = Path::new("/wt");
        let path = up::quote(root);
        let hint = |error| Failure::of_up(&error, root).hint.unwrap();
        let up = format!("run it again: branchpod up {path}");
        let down = format!("branchpod down {path}");
        assert_eq!(hint(anyhow!("x")), format!("fix the cause and {up}"));
        assert_eq!(
            hint(resume::down_first("x")),
            format!("take the pod down first: {down}\nand then {up}")
        );
        let failed = up::Failed {
            error: anyhow!("boom"),
            pod: "p".into(),
            recorded: None,
            caution: None,
        };
        let failure = Failure::of_up(&failed.into(), root);
        assert_eq!(failure.message, "boom");
        assert_eq!(
            failure.hint.unwrap(),
            format!("fix the cause and take the pod down: {down}\nand then {up}")
        );
        // In a sandbox that lets a supervisor be started, but not be talked to.
        let denied = anyhow!("os error 5").context(supervisor::Denied::to("p"));
        let failed = up::Failed {
            error: denied.context("service \"web\""),
            pod: "p".into(),
            recorded: None,
            caution: None,
        };
        assert_eq!(
            hint(failed.into()),
            format!(
                "run both commands outside of the sandbox, or as that user: first take the pod down: \
                 {down}\nand then {up}"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_unicode_is_shown_anyway() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/wt-\xff"));
        let pod = Pod {
            id: "p",
            worktree: path,
            main_checkout: Some(path),
            unfinished: None,
        };
        assert_eq!(
            serde_json::to_value(pod).unwrap(),
            json!({ "id": "p", "worktree": "/wt-\u{fffd}", "main_checkout": "/wt-\u{fffd}" })
        );
    }
}
