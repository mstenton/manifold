//! Where Manifold keeps its runtime files. Paths come from the environment
//! here and are passed down; the core never reads XDG variables itself.

use manifold_core::server::SOCKET_NAME;
use std::path::PathBuf;

/// `$XDG_RUNTIME_DIR/manifold`.
pub fn runtime_dir() -> Result<PathBuf, String> {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir).join("manifold")),
        _ => Err(
            "XDG_RUNTIME_DIR is not set, so there is nowhere to put the socket. \
                  It is normally set by your login session."
                .into(),
        ),
    }
}

pub fn socket_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join(SOCKET_NAME))
}

pub fn lock_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join("daemon.lock"))
}
