//! Who we are, as told to the daemon: package version plus the modification
//! time of this executable. A reinstall changes the second even when the
//! first stays the same, so stale code is never left answering.

use manifold_core::server::ServerInfo;
use std::time::UNIX_EPOCH;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `/proc/self/exe` names the inode actually running, even if the file on
/// disk was replaced since; `current_exe` is the fallback.
pub fn exe_mtime() -> u64 {
    let meta = std::fs::metadata("/proc/self/exe")
        .or_else(|_| std::fs::metadata(std::env::current_exe()?));
    meta.and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

pub fn server_info() -> ServerInfo {
    ServerInfo {
        version: VERSION.into(),
        exe_mtime: exe_mtime(),
    }
}
