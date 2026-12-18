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

/// The user's home folder, if the environment names one.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
}

/// `$XDG_CONFIG_HOME/manifold/init.lua` (default `~/.config`).
pub fn config_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".config")))?;
    Some(config.join("manifold/init.lua"))
}

/// `$XDG_STATE_HOME/manifold/usage.json` (default `~/.local/state`).
pub fn usage_file() -> Option<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let state = var("XDG_STATE_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".local/state")))?;
    Some(state.join("manifold/usage.json"))
}

/// `$XDG_STATE_HOME/manifold/commands.json`: the commands you have run.
pub fn commands_file() -> Option<PathBuf> {
    usage_file().map(|u| u.with_file_name("commands.json"))
}

pub fn lock_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join("daemon.lock"))
}
