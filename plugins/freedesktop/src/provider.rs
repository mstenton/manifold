//! The apps provider: serves the index of desktop entries (kept fresh by
//! [`Desktop`]) and answers the `open-with` relation: the apps that open a file.

use crate::desktop::Desktop;
use manifold_core::protocol::{Check, CheckState};
use manifold_core::{
    Answer, Bell, Cancel, Candidate, Item, Live, Provider, Query, RelationSpec, Sink, Watching,
};
use manifold_domains::{apps, files};
use std::sync::Arc;

pub struct DesktopEntries {
    desktop: Arc<Desktop>,
}

impl DesktopEntries {
    pub fn new(env: crate::env::Env) -> Self {
        Self::over(Desktop::new(env))
    }

    /// Serve what `desktop` knows (shared with the describer and the integrator).
    pub fn over(desktop: Arc<Desktop>) -> Self {
        DesktopEntries { desktop }
    }

    /// How many times the desktop data was rebuilt after the first build.
    pub fn rescans(&self) -> usize {
        self.desktop.rebuilds()
    }

    /// The apps that open `origin` (a file with a `mime`): the user's choices
    /// first (group 1), then added associations (2), then the rest (3).
    fn open_with(&self, origin: Option<&Item>, cancel: &Cancel, sink: &mut Sink) {
        let Some(mime) = origin
            .and_then(|i| i.properties.get(files::prop::MIME))
            .and_then(|m| m.as_str())
        else {
            return;
        };
        let state = self.desktop.state();
        let db = self.desktop.mimes.get();
        let mut offered = Vec::new();
        for h in state.handlers(&db, mime).iter() {
            if cancel.is_cancelled() {
                return;
            }
            offered.push(candidate(&state.index.apps[h.app]).group(h.tier));
        }
        sink.offer(offered);
    }
}

/// One app as a candidate: the name, then the generic name ("Web Browser") as an alias.
fn candidate(app: &crate::index::Indexed) -> Candidate {
    let mut names = app.names.iter();
    let mut candidate = Candidate::new(app.item.clone());
    if let Some(name) = names.next() {
        candidate = candidate.name(name.clone());
    }
    for alias in names {
        candidate = candidate.alias(alias.clone());
    }
    candidate
}

impl Provider for DesktopEntries {
    fn name(&self) -> &str {
        "desktop-entries"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == apps::DOMAIN
    }

    fn query(&self, q: &Query, cancel: &Cancel, sink: &mut Sink) {
        match q.relation.as_deref() {
            Some(files::RELATION_OPEN_WITH) => self.open_with(q.origin.as_deref(), cancel, sink),
            // Not a relation this provider answers.
            Some(_) => {}
            None => {
                let state = self.desktop.state();
                let mut offered = Vec::with_capacity(state.index.apps.len());
                for app in &state.index.apps {
                    if cancel.is_cancelled() {
                        return;
                    }
                    offered.push(candidate(app));
                }
                sink.offer(offered);
            }
        }
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        let state = self.desktop.state();
        state
            .by_id
            .get(id)
            .map(|&n| state.index.apps[n].item.clone())
    }

    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new(
            files::RELATION_OPEN_WITH,
            "Open with",
            Answer::Provider,
        )]
    }

    /// The apps change when the files they come from do, and say so.
    fn live(&self, what: Watching<'_>) -> Live {
        let ours = match what {
            Watching::Item(id) => self.desktop.state().by_id.contains_key(id),
            Watching::Query(q) => match q.relation.as_deref() {
                Some(r) => r == files::RELATION_OPEN_WITH,
                None => q.scope.is_none() && q.domain.as_deref().is_none_or(|d| d == apps::DOMAIN),
            },
        };
        if ours { Live::Pushed } else { Live::Static }
    }

    fn attach(&self, bell: Bell) {
        self.desktop.attach(bell);
    }

    fn diagnose(&self) -> Vec<Check> {
        let state = self.desktop.state();
        let index = &state.index;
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
        checks.push(match &self.desktop.watch_problem {
            None => Check::ok(
                "app watcher",
                format!(
                    "watching {} places (applications, mime data, mimeapps.list)",
                    self.desktop.watched
                ),
            ),
            Some(problem) => Check {
                name: "app watcher".into(),
                state: CheckState::Degraded,
                detail: problem.clone(),
                cost: Some(
                    "newly installed apps and changed defaults appear only after the daemon restarts"
                        .into(),
                ),
            },
        });
        checks
    }
}
