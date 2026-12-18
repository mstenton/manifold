//! Writing the daemon's own state files (usage counts now, command history
//! later) so a crash or a race never leaves half a file.
//!
//! The rule for every persisted file: *one writer*, the daemon, and writes
//! are serialised (the owner of the file holds a lock around "take the
//! current state, write it") and atomic ([`write_atomic`]: a temporary file
//! in the same directory, then a rename). A reader therefore sees either the
//! old file or the new one, and the last write always holds the latest state.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Replace the file at `path` with `bytes`, creating its directory. The data
/// is written to a uniquely named temporary file beside it, synced, and
/// renamed over the target; on failure the temporary file is removed.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}
