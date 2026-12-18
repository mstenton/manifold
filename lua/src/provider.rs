//! The items a script declares, as a provider.

use manifold_core::protocol::Check;
use manifold_core::{Cancel, Item, Matcher, Provider, Query, Sink};
use std::path::PathBuf;

/// Where the configuration came from, for `doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Source {
    /// Not loaded (tests, or a daemon with no config location).
    #[default]
    None,
    /// There is no file at this path; built-in defaults apply.
    Missing(PathBuf),
    /// Loaded from this file.
    File(PathBuf),
}

pub struct LuaProvider {
    items: Vec<Item>,
    rules: usize,
    source: Source,
}

impl LuaProvider {
    pub fn new(items: Vec<Item>, rules: usize, source: Source) -> Self {
        LuaProvider {
            items,
            rules,
            source,
        }
    }
}

impl Provider for LuaProvider {
    fn name(&self) -> &str {
        "lua"
    }

    fn serves(&self, domain: &str) -> bool {
        self.items.iter().any(|i| i.domain == domain)
    }

    /// Declared items are listed at the top level and matched by label or
    /// detail. They are never listed *inside* a folder (a scoped query).
    fn query(&self, query: &Query, _: &Cancel, sink: &mut Sink) {
        if query.scope.is_some() {
            return;
        }
        let mut matcher = Matcher::new(&query.text);
        let hits: Vec<(Item, u32)> = self
            .items
            .iter()
            .filter(|i| query.domain.as_deref().is_none_or(|d| d == i.domain))
            .filter_map(|item| {
                let by_label = matcher.score(&item.label);
                let by_detail = item.detail.as_deref().and_then(|d| matcher.score(d));
                Some((item.clone(), by_label.max(by_detail)?))
            })
            .collect();
        sink.emit_scored(hits);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        self.items.iter().find(|i| i.id == id).cloned()
    }

    fn claimed_ids(&self) -> Vec<String> {
        self.items.iter().map(|i| i.id.clone()).collect()
    }

    fn diagnose(&self) -> Vec<Check> {
        vec![match &self.source {
            Source::None => Check::ok("config", "no configuration file in use"),
            Source::Missing(path) => Check::ok(
                "config",
                format!("no {} (optional); built-in defaults", path.display()),
            ),
            Source::File(path) => Check::ok(
                "config",
                format!(
                    "{}: {} item(s), {} action rule(s)",
                    path.display(),
                    self.items.len(),
                    self.rules
                ),
            ),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifold_core::Registry;
    use manifold_core::engine::Engine;
    use std::sync::Arc;

    fn provider() -> LuaProvider {
        let mut a = Item::new("x:alpha", "files", "folder", "Alpha project");
        a.detail = Some("~/work".into());
        let b = Item::new("x:beta", "notes", "note", "Beta");
        LuaProvider::new(vec![a, b], 0, Source::None)
    }

    /// Ask through the engine, as a client would. A scope must resolve to
    /// an item, so tests that use one declare it.
    fn run(p: LuaProvider, text: &str, domain: Option<&str>, scope: Option<&str>) -> Vec<String> {
        let engine = Engine::new(Registry::new().provider(Arc::new(p)).unwrap());
        let mut got = Vec::new();
        engine.query(text, domain, scope, &Cancel::new(), &mut |batch| {
            got.extend(batch.into_iter().map(|i| i.id))
        });
        got
    }

    #[test]
    fn lists_matches_and_filters_by_domain() {
        assert_eq!(run(provider(), "", None, None).len(), 2);
        assert_eq!(run(provider(), "alp", None, None), ["x:alpha"]);
        assert_eq!(run(provider(), "work", None, None), ["x:alpha"], "detail");
        assert_eq!(run(provider(), "", Some("notes"), None), ["x:beta"]);
        let p = provider();
        assert!(p.serves("files") && p.serves("notes") && !p.serves("apps"));
    }

    #[test]
    fn nothing_is_listed_inside_a_folder() {
        let got = run(provider(), "", None, Some("x:alpha"));
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn resolves_and_claims_its_ids() {
        let p = provider();
        assert_eq!(p.resolve("x:beta").unwrap().label, "Beta");
        assert!(p.resolve("nope").is_none());
        assert_eq!(p.claimed_ids(), ["x:alpha", "x:beta"]);
    }
}
