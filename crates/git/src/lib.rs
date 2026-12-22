//! Git backend (§5.4): reads in-process with `gix`, writes and network
//! through the real `git` CLI via [`runner::GitRunner`].

pub mod backup;
pub mod commit;
pub mod conflict;
pub mod diff;
pub mod errors;
pub mod file_history;
mod fs_safe;
pub mod graph;
pub mod guard;
pub mod history;
pub mod ops;
pub mod patch;
pub mod progress;
pub mod rebase;
pub mod refs;
pub mod repo;
pub mod runner;
pub mod stash;
pub mod status;

pub use errors::{GitError, GitErrorKind};
pub use gix::ObjectId;
pub use repo::RepoPaths;
pub use runner::{GitOutput, GitRunner};
