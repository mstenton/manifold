//! Starting a process detached: its own session (so closing whatever started
//! the daemon never kills it, and a process group exists to stop later), no
//! stdin, output discarded.

use crate::capture::Capture;
use manifold_core::Context;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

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
    let (command, program) = prepared(argv, context)?;
    start(command, &program)
}

/// Like [`detached`], but stdout and stderr go to one pipe, drained into a
/// [`Capture`] by a thread (so the command never blocks on a full pipe).
pub fn capturing(argv: &[String], context: &Context) -> Result<(Child, Arc<Capture>), String> {
    let (mut command, program) = prepared(argv, context)?;
    let (reader, writer) = std::io::pipe().map_err(|e| format!("cannot make a pipe: {e}"))?;
    let writer2 = writer
        .try_clone()
        .map_err(|e| format!("cannot make a pipe: {e}"))?;
    command.stdout(writer).stderr(writer2);
    let child = start(command, &program)?;
    // `command` is gone: the parent holds no write end, so the pipe closes
    // when the process and everything it started have closed theirs.
    let capture = Arc::new(Capture::default());
    let drain = Arc::clone(&capture);
    std::thread::spawn(move || drain.drain(reader));
    Ok((child, capture))
}

fn start(mut command: Command, program: &str) -> Result<Child, String> {
    let child = command
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"));
    drop(command); // closes the parent's copies of any pipe ends
    child
}

fn prepared(argv: &[String], context: &Context) -> Result<(Command, String), String> {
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
            // Without its own session there is no group to stop later, and a
            // close of the daemon's session would reach it: refuse to start it.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((command, program.clone()))
}
