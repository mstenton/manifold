//! The apps provider: serves the index of desktop entries and keeps it
//! fresh by watching the entry directories.

use crate::env::Env;
use crate::index::{self, Index};
use manifold_core::protocol::{Check, CheckState};
use manifold_core::{Cancel, Candidate, Item, Provider, Query, Sink};
use manifold_domains::apps;
use notify::{EventKind, RecursiveMode, Watcher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Wait this long after the last change before rescanning, so installing a
/// package (many files at once) causes one rescan.
const QUIET: Duration = Duration::from_millis(300);

pub struct DesktopEntries {
    index: Arc<RwLock<Index>>,
    rescans: Arc<AtomicUsize>,
    watch_problem: Option<String>,
    watched: usize,
    // Dropping the watcher stops it (and so ends the rescan thread).
    _watcher: Option<notify::RecommendedWatcher>,
}

impl DesktopEntries {
    pub fn new(env: Env) -> Self {
        let index = Arc::new(RwLock::new(index::scan(&env)));
        let rescans = Arc::new(AtomicUsize::new(0));
        let (watcher, watched, watch_problem) = start_watching(env, &index, &rescans);
        DesktopEntries {
            index,
            rescans,
            watch_problem,
            watched,
            _watcher: watcher,
        }
    }

    /// How many times the directories were rescanned after the first scan.
    pub fn rescans(&self) -> usize {
        self.rescans.load(Ordering::SeqCst)
    }
}

fn start_watching(
    env: Env,
    index: &Arc<RwLock<Index>>,
    rescans: &Arc<AtomicUsize>,
) -> (Option<notify::RecommendedWatcher>, usize, Option<String>) {
    let (tx, rx) = mpsc::channel::<()>();
    // Only changes matter. Reading a file (which our own scan does) must not
    // count, or we would rescan forever.
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(e) = event
            && matches!(
                e.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
        {
            let _ = tx.send(());
        }
    });
    let mut watcher = match watcher {
        Ok(w) => w,
        Err(e) => return (None, 0, Some(format!("cannot watch for changes: {e}"))),
    };
    let dirs: Vec<_> = env
        .application_dirs()
        .into_iter()
        .filter(|d| d.is_dir())
        .collect();
    let mut watched = 0;
    let mut problem = None;
    for dir in &dirs {
        match watcher.watch(dir, RecursiveMode::Recursive) {
            Ok(()) => watched += 1,
            Err(e) => problem = Some(format!("cannot watch {}: {e}", dir.display())),
        }
    }
    let (index, rescans) = (Arc::clone(index), Arc::clone(rescans));
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            // Let a burst of changes settle.
            while rx.recv_timeout(QUIET).is_ok() {}
            let fresh = index::scan(&env);
            *index.write().unwrap_or_else(|e| e.into_inner()) = fresh;
            rescans.fetch_add(1, Ordering::SeqCst);
        }
    });
    (Some(watcher), watched, problem)
}

impl Provider for DesktopEntries {
    fn name(&self) -> &str {
        "desktop-entries"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == apps::DOMAIN
    }

    fn query(&self, _: &Query, cancel: &Cancel, sink: &mut Sink) {
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        let mut offered = Vec::with_capacity(index.apps.len());
        for app in &index.apps {
            if cancel.is_cancelled() {
                return;
            }
            // The name, then the generic name ("Web Browser") as an alias.
            let mut names = app.names.iter();
            let mut candidate = Candidate::new(app.item.clone());
            if let Some(name) = names.next() {
                candidate = candidate.name(name.clone());
            }
            for alias in names {
                candidate = candidate.alias(alias.clone());
            }
            offered.push(candidate);
        }
        sink.offer(offered);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        index
            .apps
            .iter()
            .find(|a| a.item.id == id)
            .map(|a| a.item.clone())
    }

    fn diagnose(&self) -> Vec<Check> {
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        let mut checks = vec![if index.scanned.is_empty() {
            Check::missing(
                "desktop entries",
                "no applications directory found in XDG_DATA_HOME or XDG_DATA_DIRS",
                "no apps to list",
            )
        } else {
            Check::ok(
                "desktop entries",
                format!(
                    "{} apps from {} director{}",
                    index.apps.len(),
                    index.scanned.len(),
                    if index.scanned.len() == 1 { "y" } else { "ies" }
                ),
            )
        }];
        checks.push(match &self.watch_problem {
            None => Check::ok(
                "app watcher",
                format!("watching {} directories", self.watched),
            ),
            Some(problem) => Check {
                name: "app watcher".into(),
                state: CheckState::Degraded,
                detail: problem.clone(),
                cost: Some("newly installed apps appear only after the daemon restarts".into()),
            },
        });
        checks
    }
}
