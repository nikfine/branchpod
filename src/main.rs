//! The `bp` binary: argument parsing and the call into the library.

use std::ffi::OsString;
use std::process::ExitCode;

use anyhow::Result;
use branchpod::cli;
use clap::{Parser, Subcommand};

const EXIT_CODES: &str = "\
Exit codes, the same with and without --json:
  0  done; status: the pod is healthy, or there is none
  1  it could not be done or looked at
  2  usage error
  3  down, gc: something is left behind
  4  status: the pod is degraded, act on the hint
  5  status: the pod is busy, wait
  6  up: a limit prevents starting a new pod

With --json, stdout has one document, also for an error (exit code 1 or 6), and everything else is on stderr.
events prints a document per line instead.
exec returns the child status instead. Only the child of exec may ask for input.";

#[derive(Parser)]
#[command(
    name = "branchpod",
    version,
    about = "A resource runtime for git worktrees",
    after_help = EXIT_CODES
)]
struct Cli {
    /// Show diagnostic spans on stderr (overrides BP_LOG).
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Write a Chrome/Perfetto timeline to a new file.
    #[arg(long, global = true, value_name = "FILE")]
    trace: Option<std::path::PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the effective configuration for a worktree (project file + local overrides).
    Config {
        /// Worktree path; defaults to the current directory.
        path: Option<OsString>,
        /// Print JSON instead of TOML.
        #[arg(long)]
        json: bool,
    },
    /// List ignored paths in the main checkout not covered by file rules. Findings exit with 0.
    Doctor {
        /// Worktree whose configuration to use; defaults to the current directory.
        path: Option<OsString>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Show whether another pod fits the current project's limits. Does not reserve a slot.
    Usage {
        /// Worktree whose configuration to use; defaults to the current directory.
        path: Option<OsString>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Provision a worktree: ports, files, commands and services from its configuration.
    ///
    /// A pod that is there already is brought up again, after a reboot for example: services that do
    /// not run are started, and the `start` of commands is run. Nothing is destroyed or created anew.
    /// If the pod is not what the configuration describes any more, or an earlier command did not
    /// finish, it has to be taken down first.
    ///
    /// A worktree that has a pod in another branchpod home (BRANCHPOD_HOME) is refused.
    ///
    /// Exits with 0 when the pod is up, 6 at an admission limit, 1 on other errors.
    Up {
        /// Worktree path; defaults to the current directory.
        path: Option<OsString>,
        /// Create the pod although the worktree has the mark of one in another branchpod home that cannot
        /// be looked at from here. Only if that home is gone for good: containers of its pod may still be
        /// there, and a later `branchpod down` then removes them, with their data. A pod that is found
        /// there is refused all the same.
        #[arg(long)]
        replace_mark: bool,
        /// Print one JSON document at the end; the progress goes to stderr.
        #[arg(long)]
        json: bool,
    },
    /// Run a program in an existing pod after its readiness hook, without starting services.
    ///
    /// PATH must be a worktree root. Without it, use the worktree around the current directory.
    /// PROGRAM and its arguments must be UTF-8. Each is rendered separately. The program inherits
    /// the terminal and runs at the worktree root. Returns its exit code, or 1 if branchpod could not run it.
    Exec {
        /// Worktree path; defaults to the current directory.
        path: Option<OsString>,
        /// Program and arguments, including any flags for the program.
        #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM")]
        argv: Vec<String>,
    },
    /// List recorded pods and their health across all projects in this home.
    ///
    /// Exits with 0 even for an empty list or unknown pods, 1 if the scan fails.
    Ls {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Watch the pods of all projects in this home: a snapshot, then a line of JSON per change.
    ///
    /// Only looks. Runs until it is interrupted or nobody reads its output any more (exits with 0
    /// then); 1 if this home cannot be watched. A `heartbeat` comes after 10 seconds of silence.
    Events {
        /// Required: there is no other output.
        #[arg(long, required = true)]
        json: bool,
    },
    /// Show the pod of a worktree, its resources and what its services are doing now.
    ///
    /// Only looks. For a service that is not running it shows the end of its log, which may hold
    /// whatever the service printed, secrets included. Exits with 0 when the pod is healthy or there
    /// is none, 4 when it is degraded (a hint says what to do), 5 when it is busy (`branchpod up`,
    /// `branchpod down`, `branchpod exec` or `branchpod gc` is at work: wait), 1 when its state cannot be read.
    Status {
        /// Root of the worktree; by default the one the current directory is in.
        path: Option<OsString>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Tear down everything recorded for a worktree's pod, in reverse order.
    ///
    /// Copied files are deleted, also those that were edited since `branchpod up`. If the worktree
    /// is a new one at the same path, its files are left alone.
    ///
    /// Works when the worktree is already gone. Exits with 0 when nothing is left, 3 when some
    /// resources are left behind (run it again once their cause is fixed), 1 when teardown could
    /// not run.
    Down {
        /// Root of the worktree; by default the one the current directory is in.
        path: Option<OsString>,
        /// Print one JSON document at the end; the text goes to stderr.
        #[arg(long)]
        json: bool,
    },
    /// Tear down pods with missing worktrees and collect orphaned services and ports.
    ///
    /// Scans all projects in this home. Only Linux and macOS check services of existing pods.
    /// Skips busy pods. Exits with 1 if a check, teardown start
    /// or registry sweep failed, otherwise 3 if anything is left behind, 0 on success.
    Gc {
        /// Print one JSON document at the end; the text goes to stderr.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a dead worktree directory. Only --yes removes it, including any edits.
    Prune {
        /// One explicit directory to inspect or remove.
        #[arg(required_unless_present = "scan")]
        path: Option<std::path::PathBuf>,
        /// List candidates directly under DIR. Never removes anything.
        #[arg(long, value_name = "DIR", conflicts_with_all = ["path", "yes", "force"])]
        scan: Option<std::path::PathBuf>,
        /// Delete instead of reporting what would go.
        #[arg(long)]
        yes: bool,
        /// Allow a directory without proof, including ordinary files. Does not imply --yes.
        #[arg(long)]
        force: bool,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print the output of a service.
    ///
    /// The bytes are printed as the service wrote them, stdout and stderr together. Reading never
    /// affects the service. With --follow, ends with 0 once the service has exited or its pod is
    /// torn down.
    ///
    /// Without a name, prints the only service of the pod; if there are several, fails and lists them.
    /// With --follow and no name, a running `branchpod up` is waited for first, as it may start more services.
    Logs {
        /// Name of the service; may be left out if the pod has only one. A single argument is always a
        /// name, never a path.
        service: Option<String>,
        /// Root of the worktree; by default the one the current directory is in.
        path: Option<OsString>,
        /// Keep printing what the service writes.
        #[arg(short, long)]
        follow: bool,
        /// How many of the last lines to print, or `all` [default: 200].
        #[arg(short = 'n', long, value_name = "N")]
        lines: Option<cli::Lines>,
    },
    /// Internal: the supervisor process of a pod, started by `branchpod up`.
    #[command(hide = true)]
    Supervise {
        /// Control channel to listen on.
        endpoint: String,
    },
}

fn main() -> ExitCode {
    let mut cli = Cli::parse();
    let json = match cli.command {
        Cmd::Config { json, .. }
        | Cmd::Doctor { json, .. }
        | Cmd::Up { json, .. }
        | Cmd::Usage { json, .. }
        | Cmd::Ls { json }
        | Cmd::Status { json, .. }
        | Cmd::Prune { json, .. }
        | Cmd::Down { json, .. }
        | Cmd::Gc { json } => json,
        // It reports errors itself, on one line.
        Cmd::Events { .. } | Cmd::Exec { .. } | Cmd::Logs { .. } | Cmd::Supervise { .. } => false,
    };
    if matches!(cli.command, Cmd::Supervise { .. }) {
        return run(cli).unwrap_or_else(|e| cli::fail(&e, false));
    }
    let trace = cli.trace.take();
    cli::logged(cli.verbose, trace.as_deref(), || {
        run(cli).unwrap_or_else(|e| cli::fail(&e, json))
    })
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Cmd::Exec { path, argv } => {
            // cli::exec has dropped the lock and removed the holder. ExitCode::from(u8)
            // would truncate a Windows process status.
            cli::exit_exec(cli::exec(path.as_deref(), &argv)?)
        }
        Cmd::Doctor { path, json } => cli::doctor(path.as_deref(), json),
        Cmd::Config { path, json } => cli::config(path.as_deref(), json),
        Cmd::Usage { path, json } => cli::usage(path.as_deref(), json),
        Cmd::Up {
            path,
            replace_mark,
            json,
        } => cli::up(path.as_deref(), replace_mark, json),
        Cmd::Ls { json } => cli::ls(json),
        Cmd::Events { .. } => Ok(cli::events()),
        Cmd::Status { path, json } => cli::status(path.as_deref(), json),
        Cmd::Down { path, json } => cli::down(path.as_deref(), json),
        Cmd::Gc { json } => cli::gc(json),
        Cmd::Prune {
            path,
            scan,
            yes,
            force,
            json,
        } => cli::prune(path.as_deref(), scan.as_deref(), yes, force, json),
        Cmd::Logs {
            service,
            path,
            follow,
            lines,
        } => cli::logs(service.as_deref(), path.as_deref(), follow, lines),
        Cmd::Supervise { endpoint } => cli::supervise(&endpoint),
    }
}
