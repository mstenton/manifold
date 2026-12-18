//! Starting a process detached: its own session (so closing whatever started
//! the daemon never kills it, and a process group exists to stop later), no
//! stdin, output discarded.

use crate::capture::Capture;
use manifold_core::Context;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

/// Find `program` the way a shell would, and give back an *absolute* path:
/// a name with a `/` is used as it is (a relative one is taken relative to
/// `base`, the directory the program will run in), anything else is looked up in
/// the `:`-separated `path` (a relative entry in it is relative to `base` too).
pub fn which(program: &str, path: &str, base: &Path) -> Option<PathBuf> {
    if program.contains('/') {
        let p = base.join(program);
        return is_executable(&p).then_some(p);
    }
    std::env::split_paths(path)
        .map(|dir| base.join(dir).join(program))
        .find(|p| is_executable(p))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The `PATH` a program is looked up in, and whose it is: the client's when the
/// context carries one, else the daemon's.
pub fn path_for(context: &Context) -> (String, &'static str) {
    match context.var("PATH") {
        Some(path) => (path.into(), "the client's PATH"),
        None => (
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
            "the daemon's PATH",
        ),
    }
}

/// The directory the program will run in: the client's when it has one that
/// exists, else the daemon's `$HOME`, else the daemon's own directory.
fn run_dir(context: &Context) -> PathBuf {
    context
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|d| d.is_dir())
        })
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"))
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
    let dir = run_dir(context);
    let (path, whose) = path_for(context);
    let resolved = which(program, &path, &dir).ok_or_else(|| {
        if program.contains('/') {
            format!(
                "command not found: {program} (relative to {})",
                dir.display()
            )
        } else {
            format!("command not found: {program} (looked on {whose})")
        }
    })?;
    let mut command = Command::new(resolved);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(&dir);
    if let Some(vars) = &context.env {
        command.env_clear().envs(vars);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_relative_program_or_path_entry_is_resolved_against_the_directory_it_runs_in() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("bin")).unwrap();
        executable(&base.path().join("bin/tool"));
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(
            which("./bin/tool", "", base.path()),
            Some(base.path().join("./bin/tool"))
        );
        assert_eq!(which("./bin/tool", "", elsewhere.path()), None);
        assert_eq!(
            which("tool", "bin", base.path()),
            Some(base.path().join("bin/tool"))
        );
        assert_eq!(which("tool", "bin", elsewhere.path()), None);
        // Absolute stays absolute, whatever the base.
        let abs = base.path().join("bin/tool");
        assert_eq!(
            which(abs.to_str().unwrap(), "", elsewhere.path()),
            Some(abs)
        );
    }

    #[test]
    fn not_found_names_whose_path_was_searched_or_which_directory() {
        let dir = tempfile::tempdir().unwrap();
        let context = Context {
            env: Some([("PATH".to_string(), "/nonexistent".to_string())].into()),
            cwd: Some(dir.path().display().to_string()),
        };
        let argv = |p: &str| vec![p.to_string()];
        let e = prepared(&argv("nope-xyz"), &context).unwrap_err();
        assert!(
            e.contains("nope-xyz") && e.contains("the client's PATH"),
            "{e}"
        );
        let e = prepared(&argv("nope-xyz"), &Context::default()).unwrap_err();
        assert!(e.contains("the daemon's PATH"), "{e}");
        let e = prepared(&argv("./nope-xyz"), &context).unwrap_err();
        assert!(
            e.contains(&format!("relative to {}", dir.path().display())),
            "{e}"
        );
    }
}
