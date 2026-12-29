//! Internals of branchpod (`bp`): a resource runtime for git worktrees.
//!
//! Not a public API: anything here may change in any release. The contract of `bp` is its `--json`
//! output and event schema.
//!
//! The library keeps the binary thin and lets integration tests call the code directly. Only `cli` is
//! public so far; other items become public once such a test needs them. `cli::up` starts the current
//! executable as the supervisor, so only the `bp` binary may call it: a test would start itself.

/// An error that is a message, with a type of its own for whoever has to tell it from others.
macro_rules! message_error {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug)]
        pub(crate) struct $name(pub(crate) String);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::error::Error for $name {}
    };
}

mod admission;
#[doc(hidden)]
pub mod cli;
mod commands;
mod config;
mod console;
mod control;
mod diagnostics;
mod doctor;
mod down;
mod events;
mod files;
mod fsutil;
mod gc;
mod inuse;
mod ledger;
mod logs;
mod mark;
mod memory;
mod plugins;
mod pod;
mod podlock;
mod ports;
mod proc;
mod program;
mod prune;
mod readiness;
mod report;
mod resume;
mod runlog;
mod services;
mod status;
mod supervisor;
#[cfg(test)]
pub(crate) mod test_support;
mod up;
mod vars;
mod worktree;
