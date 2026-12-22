//! OS integration (§5.1 `platform`): paths, the URL scheme, single
//! instance and helper IPC, keychain, editors/terminals and the file manager.

#[cfg(feature = "bench")]
pub mod bench_alloc;
#[cfg(feature = "bench")]
pub mod bench_ipc;
pub mod dirs;
pub mod ipc;
pub mod keychain;
pub mod launch;
pub mod logbuf;
pub mod memory;
pub mod redact;
pub mod safe_fs;
pub mod scheme;
pub mod updater;
pub mod url;
mod win_sec;
