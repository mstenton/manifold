//! The coordinator: runs queries and actions over whatever is registered.
//! It holds no domain logic; every decision comes from a provider, adapter
//! or integrator.

use crate::model::{Action, Context, Item};
use crate::plugin::{Cancel, Outcome, Query, Registry, Sink, id_clash};
use crate::protocol::{Check, Component, ScopeRef};
use crate::rank::{Candidate, Rank, Ranked, Scorer, order, use_points};

pub struct Engine {
    registry: Registry,
    /// Action conflicts met while answering queries, for `doctor`.
    problems: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

/// How a query ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryOutcome {
    /// More existed than was returned (the search was cut short).
    pub partial: bool,
    /// For a scoped query: the id of the scope's parent, if there is one.
    pub parent: Option<String>,
    /// For a scoped query (sent so, or made so by a prefix): the scope item.
    pub scope: Option<ScopeRef>,
    /// Set when the query could not be asked at all (the scope is unknown or
    /// ambiguous). The message names the scope; there are no results.
    pub error: Option<String>,
}

impl Engine {
    pub fn new(registry: Registry) -> Self {
        Engine {
            registry,
            problems: Default::default(),
        }
    }

    /// Fill in an item's actions: what adapters offer, minus anything no
    /// integrator can carry out right now.
    ///
    /// The result does not depend on the order adapters were registered in
    /// (that order only sets how the actions are listed):
    /// - an action may declare `replaces = <id>`: the action with that id is
    ///   dropped and this one takes its place and its default status;
    /// - otherwise two actions with the same id are an error naming both
    ///   adapters, and so are two actions that both say they are the default,
    ///   or two that replace the same one.
    ///
    /// On an error the item is left with no actions.
    pub fn decorate(&self, item: &mut Item) -> Result<(), String> {
        item.actions = Vec::new();
        let mut offered: Vec<(&str, Action)> = Vec::new();
        for adapter in &self.registry.adapters {
            for action in adapter.actions(item) {
                if self
                    .registry
                    .integrators
                    .iter()
                    .any(|i| i.can_run(item, &action))
                {
                    offered.push((adapter.name(), action));
                }
            }
        }
        // Who replaces whom: `gone[j] = Some(i)` means i replaces j.
        let mut gone: Vec<Option<usize>> = vec![None; offered.len()];
        let mut has_targets = vec![false; offered.len()];
        let mut inherits_default = vec![false; offered.len()];
        for (i, (adapter, action)) in offered.iter().enumerate() {
            let Some(target) = &action.replaces else {
                continue;
            };
            for (j, (_, other)) in offered.iter().enumerate() {
                if j == i || other.id != *target {
                    continue;
                }
                if let Some(k) = gone[j].filter(|k| *k != i) {
                    return Err(format!(
                        "item {}: action '{target}' is replaced by both '{}' (adapter '{}') and '{}' (adapter '{adapter}')",
                        item.id, offered[k].1.id, offered[k].0, action.id
                    ));
                }
                gone[j] = Some(i);
                has_targets[i] = true;
                inherits_default[i] |= other.default;
            }
        }
        let mut actions: Vec<(&str, Action)> = Vec::new();
        let mut placed = vec![false; offered.len()];
        for j in 0..offered.len() {
            let at = match gone[j] {
                Some(i) if !placed[i] => i,
                Some(_) => continue,
                None if has_targets[j] => continue, // placed where its target was
                None => j,
            };
            placed[at] = true;
            let (adapter, mut action) = (offered[at].0, offered[at].1.clone());
            action.default |= inherits_default[at];
            actions.push((adapter, action));
        }
        // A default chosen by configuration settles which action is the
        // default, so two adapters that both declared one are not an error.
        if let Some(o) = self
            .registry
            .default_overrides
            .iter()
            .find(|o| o.domain == item.domain && o.kind == item.kind)
            && actions.iter().any(|(_, a)| a.id == o.action)
        {
            for (_, a) in &mut actions {
                a.default = a.id == o.action;
            }
        }
        for (n, (adapter, action)) in actions.iter().enumerate() {
            if let Some((first, _)) = actions[..n].iter().find(|(_, a)| a.id == action.id) {
                return Err(format!(
                    "item {}: action '{}' is offered by both adapter '{first}' and adapter '{adapter}'; the later one must declare that it replaces it, or use another id",
                    item.id, action.id
                ));
            }
            if action.default
                && let Some((first, other)) = actions[..n].iter().find(|(_, a)| a.default)
            {
                return Err(format!(
                    "item {}: two default actions, '{}' (adapter '{first}') and '{}' (adapter '{adapter}')",
                    item.id, other.id, action.id
                ));
            }
        }
        item.actions = actions.into_iter().map(|(_, a)| a).collect();
        Ok(())
    }

    /// Like [`decorate`](Self::decorate) for results going to a client: a
    /// conflict leaves the item without actions and is remembered for `doctor`.
    fn decorate_or_note(&self, item: &mut Item) {
        let _ = self.decorate_noted(item);
    }

    /// [`decorate`](Self::decorate), remembering a conflict for `doctor`.
    fn decorate_noted(&self, item: &mut Item) -> Result<(), String> {
        self.decorate(item).inspect_err(|problem| {
            self.problems
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(problem.clone());
        })
    }

    /// Rate and order one batch of candidates: those that do not match the
    /// query are dropped, the rest are sorted by [`rank::order`](crate::rank::order).
    /// `scoped`: the query is inside a scope, so explicit groups count.
    pub fn rank(&self, scorer: &mut Scorer, offered: Vec<Candidate>, scoped: bool) -> Vec<Ranked> {
        let mut ranked: Vec<Ranked> = offered
            .into_iter()
            .filter_map(|c| {
                let rating = scorer.rate_candidate(&c)?;
                let used = use_points(self.registry.usage.count(&c.item.id));
                let rank = Rank::new(c.group, rating, c.depth, used, 0);
                Some(Ranked::new(c, rank))
            })
            .collect();
        ranked.sort_by(|a, b| order(a, b, scoped));
        ranked
    }

    /// Ask every provider that serves `domain` in turn, streaming batches
    /// through `emit`. Each batch is rated and ordered by the core (see
    /// [`rank`](crate::rank)). With a `scope` (an item id), only providers serving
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
        let mut scope_ref = None;
        // A prefix narrows a query that is not already narrowed. The longest
        // match wins, so `>>` beats `>` without depending on any order.
        let mut via_prefix = None;
        let (text, scope) = match (scope, &domain) {
            (None, None) => match self.strip_prefix(text) {
                Some((rest, scope, prefix)) => {
                    via_prefix = Some(prefix);
                    (rest, Some(scope))
                }
                None => (text, None),
            },
            _ => (text, scope),
        };
        if let Some(scope) = scope {
            let item = match self.resolve(scope) {
                Ok(Some(item)) => item,
                Ok(None) => {
                    return QueryOutcome {
                        error: Some(match via_prefix {
                            Some(prefix) => format!(
                                "prefix '{prefix}' is scoped to '{scope}', which no provider knows"
                            ),
                            None => format!("unknown scope '{scope}': no provider knows that item"),
                        }),
                        ..Default::default()
                    };
                }
                Err(e) => {
                    return QueryOutcome {
                        error: Some(format!("invalid scope '{scope}': {e}")),
                        ..Default::default()
                    };
                }
            };
            scope_ref = Some(ScopeRef {
                id: item.id.clone(),
                label: item.label.clone(),
            });
            domain = Some(item.domain);
            parent = self.registry.providers.iter().find_map(|p| p.parent(scope));
        }
        let query = Query {
            text: text.into(),
            domain: domain.clone(),
            scope: scope.map(Into::into),
        };
        let mut partial = false;
        let mut scorer = Scorer::new(&query.text);
        for provider in &self.registry.providers {
            if cancel.is_cancelled() {
                break;
            }
            if domain.as_deref().is_some_and(|d| !provider.serves(d)) {
                continue;
            }
            let mut decorated = |offered: Vec<Candidate>| {
                let mut ranked = self.rank(&mut scorer, offered, query.scope.is_some());
                for r in &mut ranked {
                    self.decorate_or_note(&mut r.item);
                }
                emit(ranked.into_iter().map(|r| r.item).collect());
            };
            let mut sink = Sink::new(&mut decorated);
            provider.query(&query, cancel, &mut sink);
            partial |= sink.is_partial();
        }
        QueryOutcome {
            partial,
            parent,
            scope: scope_ref,
            error: None,
        }
    }

    /// If `text` starts with a bound prefix: the rest (one separating space
    /// dropped), the scope it stands for, and the prefix text.
    fn strip_prefix<'t>(&self, text: &'t str) -> Option<(&'t str, &str, &str)> {
        let bound = self
            .registry
            .prefixes
            .iter()
            .filter(|b| !b.text.is_empty() && text.starts_with(&b.text))
            .max_by_key(|b| b.text.len())?;
        let rest = &text[bound.text.len()..];
        Some((
            rest.strip_prefix(' ').unwrap_or(rest),
            &bound.scope,
            &bound.text,
        ))
    }

    /// The prefixes in force, as (name, text, provider), for `doctor`.
    pub fn prefixes(&self) -> Vec<(String, String, String)> {
        self.registry
            .prefixes
            .iter()
            .map(|b| (b.name.clone(), b.text.clone(), b.provider.clone()))
            .collect()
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

    /// Carry out `action` (default: the one marked default) on the item with `id`.
    /// Only an action that was `Done` counts as use; browsing does not.
    pub fn act(
        &self,
        id: &str,
        action: Option<&str>,
        context: &Context,
    ) -> Result<Outcome, String> {
        let mut item = self
            .resolve(id)?
            .ok_or_else(|| format!("no such item: {id}"))?;
        self.decorate_noted(&mut item)?;
        let action = match action {
            Some(wanted) => item
                .actions
                .iter()
                .find(|a| a.id == wanted)
                .ok_or_else(|| {
                    let offered: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
                    format!("item {id} has no action '{wanted}' (offered: {offered:?})")
                })?,
            None => item.actions.iter().find(|a| a.default).ok_or_else(|| {
                if item.actions.is_empty() {
                    format!("item {id} has no actions available")
                } else {
                    let offered: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
                    format!("item {id} has no default action; name one (offered: {offered:?})")
                }
            })?,
        };
        let integrator = self
            .registry
            .integrators
            .iter()
            .find(|i| i.can_run(&item, action))
            .ok_or_else(|| format!("nothing can carry out '{}' right now", action.id))?;
        let outcome = integrator.run(&item, action, context)?;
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
        for o in &r.default_overrides {
            checks.push(Check::ok(
                "default action",
                format!(
                    "{}/{}: '{}' (set by configuration)",
                    o.domain, o.kind, o.action
                ),
            ));
        }
        for b in &r.prefixes {
            checks.push(if b.text.is_empty() {
                Check::ok(
                    "prefix",
                    format!("'{}' ({}) is removed by configuration", b.name, b.provider),
                )
            } else {
                Check::ok(
                    "prefix",
                    format!(
                        "{} narrows a query to '{}' ({})",
                        b.text, b.name, b.provider
                    ),
                )
            });
        }
        for problem in self
            .problems
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            checks.push(Check {
                name: "actions".into(),
                state: crate::protocol::CheckState::Degraded,
                detail: problem.clone(),
                cost: Some("that item is shown without actions".into()),
            });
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
