//! The coordinator: runs queries and actions over whatever is registered.
//! It holds no domain logic; every decision comes from a provider, adapter
//! or integrator.

use crate::model::{Action, Item};
use crate::plugin::{Cancel, Outcome, Query, Registry, Sink, id_clash};
use crate::protocol::{Check, Component};

pub struct Engine {
    registry: Registry,
}

/// How a query ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryOutcome {
    /// More existed than was returned (the search was cut short).
    pub partial: bool,
    /// For a scoped query: the id of the scope's parent, if there is one.
    pub parent: Option<String>,
}

impl Engine {
    pub fn new(registry: Registry) -> Self {
        Engine { registry }
    }

    /// Fill in an item's actions: what adapters offer, minus anything no
    /// integrator can carry out right now. Adapters are asked in
    /// registration order, which is the order actions are listed in (the
    /// first is the default). An action with the same id as an earlier
    /// one *replaces* it, in its place, so a later adapter (the user's
    /// configuration) can change what `open` does without changing where
    /// `open` is in the list.
    pub fn decorate(&self, item: &mut Item) {
        let mut actions: Vec<Action> = Vec::new();
        for adapter in &self.registry.adapters {
            for action in adapter.actions(item) {
                let runnable = self
                    .registry
                    .integrators
                    .iter()
                    .any(|i| i.can_run(item, &action));
                if !runnable {
                    continue;
                }
                match actions.iter_mut().find(|a| a.id == action.id) {
                    Some(existing) => *existing = action,
                    None => actions.push(action),
                }
            }
        }
        item.actions = actions;
    }

    /// Ask every provider that serves `domain` in turn, streaming batches
    /// through `emit`. Each batch is ordered by match score plus a usage
    /// boost, then label. With a `scope` (an item id), only providers serving
    /// that item's domain are asked, and the scope's parent is reported.
    pub fn query(
        &self,
        text: &str,
        domain: Option<&str>,
        scope: Option<&str>,
        cancel: &Cancel,
        emit: &mut dyn FnMut(Vec<Item>),
    ) -> QueryOutcome {
        let mut domain = domain.map(String::from);
        let mut parent = None;
        if let Some(scope) = scope {
            let Ok(Some(item)) = self.resolve(scope) else {
                return QueryOutcome::default();
            };
            domain = Some(item.domain);
            parent = self.registry.providers.iter().find_map(|p| p.parent(scope));
        }
        let query = Query {
            text: text.into(),
            domain: domain.clone(),
            scope: scope.map(Into::into),
        };
        let mut partial = false;
        for provider in &self.registry.providers {
            if cancel.is_cancelled() {
                break;
            }
            if domain.as_deref().is_some_and(|d| !provider.serves(d)) {
                continue;
            }
            let mut decorated = |scored: Vec<(Item, u32)>| {
                let mut ranked: Vec<(u32, Item)> = scored
                    .into_iter()
                    .map(|(item, score)| (score + self.registry.usage.boost(&item.id), item))
                    .collect();
                ranked.sort_by(|(a, x), (b, y)| {
                    b.cmp(a)
                        .then_with(|| x.label.to_lowercase().cmp(&y.label.to_lowercase()))
                });
                let mut items: Vec<Item> = ranked.into_iter().map(|(_, item)| item).collect();
                for item in &mut items {
                    self.decorate(item);
                }
                emit(items);
            };
            let mut sink = Sink::new(&mut decorated);
            provider.query(&query, cancel, &mut sink);
            partial |= sink.is_partial();
        }
        QueryOutcome { partial, parent }
    }

    /// Find the item with this id. Every provider is asked; if two know it
    /// the answer is an error naming both, never "whichever came first".
    fn resolve(&self, id: &str) -> Result<Option<Item>, String> {
        let mut found: Option<(&str, Item)> = None;
        for provider in &self.registry.providers {
            if let Some(item) = provider.resolve(id) {
                if let Some((first, _)) = &found {
                    return Err(id_clash(id, first, provider.name()));
                }
                found = Some((provider.name(), item));
            }
        }
        Ok(found.map(|(_, item)| item))
    }

    /// Carry out `action` (default: the first offered) on the item with `id`.
    /// Only an action that was `Done` counts as use; browsing does not.
    pub fn act(&self, id: &str, action: Option<&str>) -> Result<Outcome, String> {
        let mut item = self
            .resolve(id)?
            .ok_or_else(|| format!("no such item: {id}"))?;
        self.decorate(&mut item);
        let action = match action {
            Some(wanted) => item
                .actions
                .iter()
                .find(|a| a.id == wanted)
                .ok_or_else(|| {
                    let offered: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
                    format!("item {id} has no action '{wanted}' (offered: {offered:?})")
                })?,
            None => item
                .actions
                .first()
                .ok_or_else(|| format!("item {id} has no actions available"))?,
        };
        let integrator = self
            .registry
            .integrators
            .iter()
            .find(|i| i.can_run(&item, action))
            .ok_or_else(|| format!("nothing can carry out '{}' right now", action.id))?;
        let outcome = integrator.run(&item, action)?;
        if outcome == Outcome::Done {
            self.registry.usage.record(&item.id);
        }
        Ok(outcome)
    }

    pub fn components(&self) -> Vec<Component> {
        let r = &self.registry;
        let part = |role: &str, name: &str| Component {
            role: role.into(),
            name: name.into(),
        };
        let mut out = Vec::new();
        out.extend(r.providers.iter().map(|p| part("provider", p.name())));
        out.extend(r.adapters.iter().map(|a| part("adapter", a.name())));
        out.extend(r.integrators.iter().map(|i| part("integrator", i.name())));
        out
    }

    pub fn doctor(&self) -> Vec<Check> {
        let r = &self.registry;
        let mut checks = vec![r.usage.diagnose()];
        if r.providers.is_empty() {
            checks.push(Check::missing(
                "domains",
                "no domains loaded",
                "nothing to search",
            ));
        } else {
            checks.push(Check::ok(
                "domains",
                format!("{} provider(s) loaded", r.providers.len()),
            ));
        }
        for p in &r.providers {
            checks.extend(p.diagnose());
        }
        for a in &r.adapters {
            checks.extend(a.diagnose());
        }
        for i in &r.integrators {
            checks.extend(i.diagnose());
        }
        checks
    }
}
