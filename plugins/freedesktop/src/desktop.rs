//! What the plugin knows about the desktop, in one place that is kept fresh:
//! the apps (by position and by id), the system's mime data, and which apps
//! open which types. The apps provider, the file-types describer and the
//! open-with integrator all read it, so they always agree.
//!
//! One watcher covers everything this is built from: the application
//! directories, the `mime/` data directories and `mimeapps.list`. A change
//! rebuilds the whole state once things go quiet and rings the bell, so a
//! watch on the apps, or on what opens a file, hears of it.

use crate::env::Env;
use crate::index::{self, Index};
use crate::mime::{MimeDb, Mimes};
use crate::mimeapps::MimeApps;
use manifold_core::Bell;
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

/// Wait this long after the last change before rebuilding, so installing a
/// package (many files at once) causes one rebuild.
const QUIET: Duration = Duration::from_millis(300);

/// An app that opens a type, and how well the user's settings say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handler {
    /// Position in [`State::index`].
    pub app: usize,
    /// 1: the user's chosen app (`Default Applications`); 2: one they added;
    /// 3: it says so itself (`MimeType=`).
    pub tier: u32,
}

/// Everything built from the files on disk, replaced whole on a change.
pub struct State {
    pub index: Index,
    pub by_id: HashMap<String, usize>,
    pub assoc: MimeApps,
    /// Canonical type to the apps that say they open it.
    declared: HashMap<String, Vec<usize>>,
    /// `handlers` answers, by the type asked about.
    memo: Mutex<HashMap<String, Arc<Vec<Handler>>>>,
}

impl State {
    fn build(env: &Env, db: &MimeDb) -> State {
        let index = index::scan(env);
        let by_id = index
            .apps
            .iter()
            .enumerate()
            .map(|(n, a)| (a.item.id.clone(), n))
            .collect();
        let mut declared: HashMap<String, Vec<usize>> = HashMap::new();
        for (n, app) in index.apps.iter().enumerate() {
            for mime in &app.mimes {
                let list = declared.entry(db.canonical(mime).to_string()).or_default();
                if !list.contains(&n) {
                    list.push(n);
                }
            }
        }
        State {
            index,
            by_id,
            assoc: MimeApps::load(env),
            declared,
            memo: Mutex::default(),
        }
    }

    /// The apps that open a file of type `mime`, best first: the user's
    /// choices, then what they added, then whatever says it opens the type;
    /// for the type itself, then for each type it is a kind of. An app taken
    /// off a type in `mimeapps.list` is not offered for it.
    pub fn handlers(&self, db: &MimeDb, mime: &str) -> Arc<Vec<Handler>> {
        if let Some(found) = self
            .memo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(mime)
        {
            return Arc::clone(found);
        }
        let mut order: Vec<Handler> = Vec::new();
        let mut add = |app: usize, tier: u32| match order.iter_mut().find(|h| h.app == app) {
            Some(have) => have.tier = have.tier.min(tier),
            None => order.push(Handler { app, tier }),
        };
        for kind in db.kinds_of(mime) {
            let removed = self.assoc.removed.get(&kind);
            let allowed = |id: &str| removed.is_none_or(|r| !r.contains(id));
            for id in self.assoc.default.get(&kind).into_iter().flatten() {
                if let Some(&app) = self.by_id.get(id).filter(|_| allowed(id)) {
                    add(app, 1);
                }
            }
            for id in self.assoc.added.get(&kind).into_iter().flatten() {
                if let Some(&app) = self.by_id.get(id).filter(|_| allowed(id)) {
                    add(app, 2);
                }
            }
            for &app in self.declared.get(&kind).into_iter().flatten() {
                if allowed(&self.index.apps[app].item.id) {
                    add(app, 3);
                }
            }
        }
        // Stable: within a tier, the type itself before what it is a kind of.
        order.sort_by_key(|h| h.tier);
        let order = Arc::new(order);
        self.memo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(mime.to_string(), Arc::clone(&order));
        order
    }
}

pub struct Desktop {
    env: Env,
    pub mimes: Arc<Mimes>,
    state: RwLock<Arc<State>>,
    rebuilds: AtomicUsize,
    bell: Mutex<Option<Bell>>,
    pub watched: usize,
    pub watch_problem: Option<String>,
    // Dropping the watcher stops it (and so ends the rebuild thread).
    _watcher: Option<notify::RecommendedWatcher>,
}

impl Desktop {
    pub fn new(env: Env) -> Arc<Desktop> {
        let mimes = Arc::new(Mimes::new(MimeDb::load(&env.data_dirs())));
        let state = State::build(&env, &mimes.get());
        let (tx, rx) = mpsc::channel::<()>();
        let (watcher, watched, watch_problem) = watch(&env, tx);
        let desktop = Arc::new(Desktop {
            env,
            mimes,
            state: RwLock::new(Arc::new(state)),
            rebuilds: AtomicUsize::new(0),
            bell: Mutex::new(None),
            watched,
            watch_problem,
            _watcher: watcher,
        });
        let weak: Weak<Desktop> = Arc::downgrade(&desktop);
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                // Let a burst of changes settle.
                while rx.recv_timeout(QUIET).is_ok() {}
                let Some(desktop) = weak.upgrade() else {
                    return;
                };
                desktop.rebuild();
            }
        });
        desktop
    }

    pub fn state(&self) -> Arc<State> {
        Arc::clone(&self.state.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Rebuild from the files on disk now and tell anyone watching.
    pub fn rebuild(&self) {
        self.mimes.replace(MimeDb::load(&self.env.data_dirs()));
        let fresh = State::build(&self.env, &self.mimes.get());
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(fresh);
        self.rebuilds.fetch_add(1, Ordering::SeqCst);
        if let Some(bell) = &*self.bell.lock().unwrap_or_else(|e| e.into_inner()) {
            bell.ring();
        }
    }

    /// How many times it was rebuilt after the first build.
    pub fn rebuilds(&self) -> usize {
        self.rebuilds.load(Ordering::SeqCst)
    }

    pub fn attach(&self, bell: Bell) {
        *self.bell.lock().unwrap_or_else(|e| e.into_inner()) = Some(bell);
    }
}

/// Watch what the state is built from. Only changes count: reading a file
/// (as our own rebuild does) must not, or it would rebuild forever.
fn watch(
    env: &Env,
    tx: mpsc::Sender<()>,
) -> (Option<notify::RecommendedWatcher>, usize, Option<String>) {
    let config_dirs = env.config_dirs();
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(e) = event else { return };
        if !matches!(
            e.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
        ) {
            return;
        }
        // A config directory holds many things: only mimeapps.list matters.
        let relevant = e.paths.iter().any(|p| {
            !p.parent()
                .is_some_and(|d| config_dirs.iter().any(|c| c == d))
                || p.file_name().is_some_and(|n| n == "mimeapps.list")
        });
        if relevant {
            let _ = tx.send(());
        }
    });
    let mut watcher = match watcher {
        Ok(w) => w,
        Err(e) => return (None, 0, Some(format!("cannot watch for changes: {e}"))),
    };
    let mut places: Vec<(PathBuf, RecursiveMode)> = Vec::new();
    places.extend(
        env.application_dirs()
            .into_iter()
            .map(|d| (d, RecursiveMode::Recursive)),
    );
    places.extend(
        env.data_dirs()
            .into_iter()
            .map(|d| (d.join("mime"), RecursiveMode::NonRecursive)),
    );
    places.extend(
        env.config_dirs()
            .into_iter()
            .map(|d| (d, RecursiveMode::NonRecursive)),
    );
    let (mut watched, mut problem) = (0, None);
    for (dir, mode) in places.into_iter().filter(|(d, _)| d.is_dir()) {
        match watcher.watch(&dir, mode) {
            Ok(()) => watched += 1,
            Err(e) => problem = Some(format!("cannot watch {}: {e}", dir.display())),
        }
    }
    (Some(watcher), watched, problem)
}
