//! Starting a process detached: its own session (so closing whatever started
//! the daemon never kills it, and a process group exists to stop later), no
//! stdin, output discarded.

use manifold_core::Context;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Find `program` the way a shell would: a name with a `/` is used as it is,
/// anything else is looked up in the `:`-separated `path`.
pub fn which(program: &str, path: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let p = PathBuf::from(program);
        return is_executable(&p).then_some(p);
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|p| is_executable(p))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The `PATH` a command is looked up in: the client's, else the daemon's.
pub fn path_for(context: &Context) -> String {
    context
        .var("PATH")
        .map(String::from)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into())
}

/// Start `argv` detached. It runs in the client's environment and directory
/// when the context has them, else the daemon's environment and `$HOME`.
pub fn detached(argv: &[String], context: &Context) -> Result<Child, String> {
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let resolved = which(program, &path_for(context))
        .ok_or_else(|| format!("command not found: {program}"))?;
    let mut command = Command::new(resolved);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(vars) = &context.env {
        command.env_clear().envs(vars);
    }
    let dir = context
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|d| d.is_dir())
        });
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))
}
