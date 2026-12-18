//! One merged list: providers describe, the engine rates and merges, and a
//! snapshot is sent whole, not too often, and only when it changed.

use manifold_core::engine::{Engine, FIRST_SNAPSHOT, Snapshot};
use manifold_core::{Cancel, Candidate, Item, Provider, Query, Registry, Sink};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Offers fixed candidates in one domain, after an optional delay.
struct Offer {
    name: &'static str,
    domain: &'static str,
    delay: Duration,
    make: fn(&str) -> Vec<Candidate>,
}

impl Provider for Offer {
    fn name(&self) -> &str {
        self.name
    }

    fn serves(&self, domain: &str) -> bool {
        domain == self.domain
    }

    fn query(&self, query: &Query, _: &Cancel, sink: &mut Sink) {
        std::thread::sleep(self.delay);
        sink.offer((self.make)(&query.text));
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        Some(Item::new(id, self.domain, "thing", id))
    }
}

fn thing(domain: &str, id: &str, label: &str) -> Candidate {
    Candidate::new(Item::new(id, domain, "thing", label))
}

fn engine(providers: Vec<Offer>) -> Engine {
    let mut registry = Registry::new();
    for p in providers {
        registry = registry.provider(Arc::new(p)).unwrap();
    }
    Engine::new(registry)
}

fn snapshots(
    engine: &Engine,
    text: &str,
    domain: Option<&str>,
    scope: Option<&str>,
) -> Vec<Snapshot> {
    let seen = Mutex::new(Vec::new());
    engine.query_ranked(text, domain, scope, &Cancel::new(), &|s| {
        seen.lock().unwrap().push(s)
    });
    seen.into_inner().unwrap()
}

fn labels(s: &Snapshot) -> Vec<&str> {
    s.items.iter().map(|i| i.label.as_str()).collect()
}

fn apps(_: &str) -> Vec<Candidate> {
    vec![thing("apps", "app:hypr", "Hyprland")]
}
fn files(_: &str) -> Vec<Candidate> {
    vec![thing("files", "/home/.config/hypr", "hypr")]
}

#[test]
fn providers_in_two_domains_are_one_list_ordered_by_match_not_by_provider() {
    // Apps are registered first, but the exact name beats the prefix match.
    let e = engine(vec![
        Offer {
            name: "apps",
            domain: "apps",
            delay: Duration::ZERO,
            make: apps,
        },
        Offer {
            name: "files",
            domain: "files",
            delay: Duration::ZERO,
            make: files,
        },
    ]);
    let all = snapshots(&e, "hypr", None, None);
    assert_eq!(all.len(), 1, "a quick query is one stable list");
    assert_eq!(labels(&all[0]), ["hypr", "Hyprland"]);
    assert_eq!(all[0].items.len(), all[0].ranks.len());
    assert_eq!(all[0].ranks[0].class.0, 1);
    assert_eq!(all[0].ranks[1].class.0, 3);
}

#[test]
fn a_slow_provider_does_not_make_the_list_jump() {
    // The files provider takes much longer than the first-snapshot delay: the
    // apps are shown early, then the list settles once. Never one snapshot per
    // batch, and never a third.
    let slow = FIRST_SNAPSHOT * 4;
    let e = engine(vec![
        Offer {
            name: "apps",
            domain: "apps",
            delay: Duration::ZERO,
            make: apps,
        },
        Offer {
            name: "files",
            domain: "files",
            delay: slow,
            make: files,
        },
    ]);
    let all = snapshots(&e, "hypr", None, None);
    assert_eq!(
        all.len(),
        2,
        "{:?}",
        all.iter().map(labels).collect::<Vec<_>>()
    );
    assert_eq!(labels(&all[0]), ["Hyprland"], "the early list");
    assert_eq!(labels(&all[1]), ["hypr", "Hyprland"], "the settled list");
}

#[test]
fn a_provider_that_adds_nothing_new_sends_nothing_more() {
    fn nothing(_: &str) -> Vec<Candidate> {
        Vec::new()
    }
    let e = engine(vec![
        Offer {
            name: "apps",
            domain: "apps",
            delay: Duration::ZERO,
            make: apps,
        },
        Offer {
            name: "files",
            domain: "files",
            delay: FIRST_SNAPSHOT * 3,
            make: nothing,
        },
    ]);
    // The early snapshot went out while files was thinking; its empty answer
    // changes nothing, so the list is not sent again.
    assert_eq!(snapshots(&e, "hypr", None, None).len(), 1);
}

#[test]
fn groups_order_a_domain_listing_but_not_a_plain_search() {
    fn grouped(_: &str) -> Vec<Candidate> {
        vec![
            thing("things", "late", "alpha").group(1),
            thing("things", "early", "zeta").group(0),
        ]
    }
    let e = engine(vec![Offer {
        name: "things",
        domain: "things",
        delay: Duration::ZERO,
        make: grouped,
    }]);
    // `list things`: scoped to a domain, so the layout counts.
    let listed = snapshots(&e, "", Some("things"), None);
    assert_eq!(labels(&listed[0]), ["zeta", "alpha"]);
    // A search across everything ignores groups: alphabetical here.
    let searched = snapshots(&e, "", None, None);
    assert_eq!(labels(&searched[0]), ["alpha", "zeta"]);
}

#[test]
fn a_pinned_row_stays_whatever_is_typed_and_a_plain_row_must_match() {
    fn page(_: &str) -> Vec<Candidate> {
        vec![
            thing("things", "status", "exited (0)").pinned().group(0),
            thing("things", "l0", "banana").group(1),
            thing("things", "l1", "apple").group(2),
        ]
    }
    let e = engine(vec![Offer {
        name: "things",
        domain: "things",
        delay: Duration::ZERO,
        make: page,
    }]);
    let s = snapshots(&e, "ap", Some("things"), None);
    assert_eq!(labels(&s[0]), ["exited (0)", "apple"]);
}

#[test]
fn with_nothing_typed_what_you_use_comes_first_and_the_name_only_breaks_ties() {
    use manifold_core::Usage;
    fn three(_: &str) -> Vec<Candidate> {
        vec![
            thing("things", "a", "Alpha"),
            thing("things", "b", "Beta"),
            thing("things", "c", "Gamma"),
            thing("things", "d", "Delta"),
        ]
    }
    let usage = Arc::new(Usage::in_memory());
    usage.record("c");
    usage.record("c");
    usage.record("b");
    let registry = Registry::new()
        .usage(Arc::clone(&usage))
        .provider(Arc::new(Offer {
            name: "things",
            domain: "things",
            delay: Duration::ZERO,
            make: three,
        }))
        .unwrap();
    let e = Engine::new(registry);
    let s = snapshots(&e, "", None, None);
    // Used twice, used once, then the unused ones alphabetically.
    assert_eq!(labels(&s[0]), ["Gamma", "Beta", "Alpha", "Delta"]);
}
