//! Persistent data (§5.8): `settings.toml` and `gh-rustop.db`.

pub mod db;
pub mod guard;
pub mod settings;

pub use db::{Draft, RepoId, RepoRecord, RepoSummary, Store, StoreError};
pub use settings::Settings;
