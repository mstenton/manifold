//! Writing the daemon's own state files (usage counts now, command history
//! later) so a crash or a race never leaves half a file.
//!
//! The rule for every persisted file: *one writer*, the daemon, and writes
//! are serialised (the owner of the file holds a lock around "take the
//! current state, write it") and atomic ([`write_atomic`]: a temporary file
//! in the same directory, then a rename). A reader therefore sees either the
//! old file or the new one, and the last write always holds the latest state.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Read a state file, and make it private (0600) if an older version left it
/// readable by others. A file that cannot be tightened is still read.
pub fn read_private(path: &Path) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    if let Ok(meta) = std::fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(text)
}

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
        // Private to the user: `commands.json` can hold what was typed at the
        // prompt, secrets included.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_state_file_is_created_private_whatever_the_umask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/commands.json");
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(mode(&path), 0o600);
        // A rewrite keeps it private.
        write_atomic(&path, b"{\"a\":1}").unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_file_an_older_version_left_readable_is_tightened_when_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.json");
        std::fs::write(&path, "{\"commands\":[]}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_private(&path).unwrap(), "{\"commands\":[]}");
        assert_eq!(mode(&path), 0o600);
        assert!(read_private(&dir.path().join("missing")).is_err());
    }
}
