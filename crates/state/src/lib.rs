//! Application state and the controller that changes it (§5.1 `state`).
//!
//! The UI reads `Arc<AppState>` snapshots and sends `Action`s; everything
//! else (Git, GitHub, the database) happens on the controller's runtime.

mod action;
mod controller;
mod model;
mod watch;

mod branches;
mod changes;
mod conflicts;
mod github;
mod graph;
mod history;
pub mod links;
mod pulls;
mod repos;
mod stashes;
pub mod summary;
mod sync;
mod updater;

pub use action::{Action, PublishOptions};
pub use controller::{Controller, ControllerConfig};
pub use model::*;
pub use pulls::PrChange;
#[cfg(feature = "bench")]
pub use repos::STATUS_APPLIED;

pub use gh_rustop_git as git;
pub use gh_rustop_github as gh;
pub use gh_rustop_platform as platform;
pub use gh_rustop_store as store;
pub mod templates;
