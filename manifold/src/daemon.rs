//! `manifold daemon`: the service. This is the one place that decides what
//! is registered with the core.

use crate::{identity, paths, signals};
use manifold_core::server::Reload;
use manifold_core::{Registry, Usage, server};
use manifold_domains::apps::AppsAdapter;
use manifold_domains::commands::CommandsAdapter;
use manifold_domains::files::FilesAdapter;
use manifold_lua as lua;
use manifold_plugin_filesystem as filesystem;
use manifold_plugin_freedesktop as freedesktop;
use manifold_plugin_linux as linux;
use manifold_plugin_shell as shell;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn run() -> Result<(), String> {
    let dir = paths::runtime_dir()?;
    server::prepare_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    // One daemon at a time. A daemon being replaced removes its socket first
    // and holds the lock until its actions and runs are stopped, so a new one
    // waits out that whole shutdown (see [`HANDOVER`]).
    let lock = match lock(&paths::lock_path()?, &dir.join(server::SOCKET_NAME))? {
        Lock::Held(lock) => lock,
        Lock::AlreadyRunning(pid) => {
            eprintln!(
                "a daemon is already running{}; nothing to do",
                pid_note(pid)
            );
            return Ok(());
        }
    };

    // The id of a private command (a line starting with a space) holds the
    // line, so usage never counts or saves those, and drops any an older
    // version saved.
    let usage = Arc::new(
        paths::usage_file()
            .map_or_else(Usage::in_memory, Usage::persistent)
            .ignoring(manifold_domains::commands::is_private_id),
    );
    // A broken config must not stop the daemon: start on the defaults and
    // let `doctor` say what is wrong until a reload succeeds.
    // The record of runs outlives every reload (a reload rebuilds the engine,
    // not what is running).
    let runs =
        Arc::new(paths::commands_file().map_or_else(shell::Store::new, shell::Store::persistent));
    let (registry, problem) = match build(&usage, &runs) {
        Ok(registry) => (registry, None),
        Err(problem) => (
            assemble(&usage, &runs, &lua::Config::default())?,
            Some(problem),
        ),
    };
    let reload = Reload {
        rebuild: Some(Box::new({
            let runs = Arc::clone(&runs);
            move || build(&usage, &runs)
        })),
        problem,
    };
    let listener = server::bind(&dir).map_err(|e| format!("cannot bind socket: {e}"))?;
    // SIGTERM and SIGINT are a requested shutdown, handled exactly like a
    // client's `shutdown` (what a reinstall sends): the daemon asks itself.
    let socket = dir.join(server::SOCKET_NAME);
    signals::on_termination(move || request_own_shutdown(&socket))
        .map_err(|e| format!("cannot handle signals: {e}"))?;
    let result = server::serve_with(registry, reload, identity::server_info(), listener);
    // Runs that hold a pipe to this daemon cannot outlive it: stop them.
    shell::stop_captured(&runs);
    drop(lock);
    result.map_err(|e| format!("server stopped: {e}"))
}

/// Ask this daemon, over its own socket, to shut down: the same request a
/// reinstall sends, so everything that happens then happens now. If the
/// socket does not answer, clean up directly and exit.
fn request_own_shutdown(socket: &std::path::Path) {
    for _ in 0..20 {
        let asked = manifold_core::Client::connect(socket).and_then(|mut client| {
            client.hello(identity::VERSION, identity::build_id())?;
            client.shutdown()
        });
        if asked.is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(socket);
    std::process::exit(1);
}

/// Read the configuration and build what the daemon is made of from it. Used
/// at start-up and by every `reload`; an `Err` means "keep what is running".
fn build(usage: &Arc<Usage>, runs: &Arc<shell::Store>) -> Result<Registry, String> {
    let config = match paths::config_file() {
        Some(path) => lua::load(&path, paths::home().as_deref())?,
        None => lua::Config::default(),
    };
    assemble(usage, runs, &config)
}

/// What this daemon is made of. The one place that names plugins: the core
/// knows none of them, and plugins know nothing of each other. Settings from
/// the configuration are handed to the plugin each one belongs to here.
fn assemble(
    usage: &Arc<Usage>,
    runs: &Arc<shell::Store>,
    config: &lua::Config,
) -> Result<Registry, String> {
    let settings = &config.settings;
    let registry = Registry::new().usage(Arc::clone(usage));
    let registry = lua::register_items(registry, config)?;
    let env = freedesktop::Env::from_process();
    // The terminal is chosen once, by the plugin that knows about desktops,
    // and handed to the shell plugin as a function: plugins never depend on
    // each other.
    let terminal = freedesktop::terminal_wrapper(&env, settings.terminal.as_deref());
    let registry = freedesktop::register(
        registry,
        env,
        &freedesktop::Settings {
            terminal: settings.terminal.clone(),
            opener: settings.opener.clone(),
        },
    )?;
    let registry = shell::register(
        registry,
        shell::Settings {
            terminal,
            shell: settings.shell.clone(),
            store: Some(Arc::clone(runs)),
        },
    )?;
    let registry = linux::register(registry)?;
    let mut files = filesystem::Settings::new(paths::home());
    if let Some(roots) = &settings.file_roots {
        files.roots = roots.iter().map(PathBuf::from).collect();
    }
    files.extra_ignore = settings.ignore.clone();
    let registry = filesystem::register(registry, files)?;
    // The script's rules are listed after the built-in actions. Nothing else
    // depends on this order: replacing and defaults are declared.
    let registry = registry
        .adapter(Arc::new(AppsAdapter))
        .adapter(Arc::new(FilesAdapter))
        .adapter(Arc::new(CommandsAdapter));
    // Prefixes are registered by providers; the script may rebind or remove
    // them once every provider is in (a clash or unknown name fails the build).
    let registry = registry.rebind_prefixes(settings.prefixes.clone())?;
    // Weights name domains, so they check against the providers just loaded.
    let registry = registry
        .weights(settings.weights.clone())
        .map_err(|e| format!("manifold.settings: weights: {e}"))?;
    // Default actions the script chose by name win over what adapters declared.
    let registry = lua::register_defaults(registry, config)?;
    Ok(lua::register_actions(registry, config))
}

/// How long a shutdown can take after the socket is gone: actions already
/// running finish (up to [`server::ACTIONS_GRACE`]), then runs that hold a
/// pipe are stopped (up to [`shell::STOP_GRACE`]), then a margin for the rest
/// (saving state, exiting). The new daemon's lock wait and the client's wait
/// for the old daemon are both this long, so neither gives up while the old
/// daemon is still doing what it was asked to.
pub const HANDOVER: Duration = Duration::from_secs(
    server::ACTIONS_GRACE.as_secs() + shell::STOP_GRACE.as_secs() + HANDOVER_MARGIN_S,
);
const HANDOVER_MARGIN_S: u64 = 4;

enum Lock {
    Held(File),
    /// A daemon is serving on the socket (its pid, if it wrote one).
    AlreadyRunning(Option<u32>),
}

/// The pid the lock's holder wrote into the file, if any.
pub fn lock_holder(path: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn pid_note(pid: Option<u32>) -> String {
    pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
}

/// Take `daemon.lock`. A daemon that answers on `socket` is left alone at
/// once; otherwise the holder is shutting down, and its lock is waited for
/// up to [`HANDOVER`]. The holder's pid is written into the file, so a
/// waiting client can say what it waits for.
fn lock(path: &std::path::Path, socket: &std::path::Path) -> Result<Lock, String> {
    use std::io::Write;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let deadline = Instant::now() + HANDOVER;
    loop {
        match file.try_lock() {
            Ok(()) => {
                file.set_len(0)
                    .and_then(|()| file.write_all(std::process::id().to_string().as_bytes()))
                    .and_then(|()| file.flush())
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                return Ok(Lock::Held(file));
            }
            Err(TryLockError::WouldBlock) => {
                if std::os::unix::net::UnixStream::connect(socket).is_ok() {
                    return Ok(Lock::AlreadyRunning(lock_holder(path)));
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "cannot start: the previous daemon{} still holds {} after {} s \
                         (it is stopping actions or runs); try again in a moment",
                        pid_note(lock_holder(path)),
                        path.display(),
                        HANDOVER.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::Error(e)) => return Err(format!("cannot lock: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_wait_outlasts_everything_a_shutdown_does_after_the_socket_is_gone() {
        // The old daemon removes its socket, then waits for actions in flight
        // and then stops runs that hold a pipe, all while holding the lock.
        // A new daemon (and a client waiting for it) that gave up sooner
        // would fail a restart for no reason. This is the restart race of 0.4.0.
        let shutdown = server::ACTIONS_GRACE + shell::STOP_GRACE;
        assert!(
            HANDOVER > shutdown,
            "the wait ({HANDOVER:?}) must outlast the shutdown ({shutdown:?})"
        );
        assert!(HANDOVER >= shutdown + Duration::from_secs(2), "no margin");
    }

    #[test]
    fn a_daemon_that_is_already_serving_is_left_alone_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (lock_file, socket) = (dir.path().join("daemon.lock"), dir.path().join("s.sock"));
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let Lock::Held(first) = lock(&lock_file, &socket).unwrap() else {
            panic!("free lock not taken");
        };
        let started = Instant::now();
        let Lock::AlreadyRunning(pid) = lock(&lock_file, &socket).unwrap() else {
            panic!("a held lock with a live socket must say so");
        };
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(pid, Some(std::process::id()));
        drop(first);
    }
}
