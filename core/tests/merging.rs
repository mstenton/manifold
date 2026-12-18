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

fn weighted(weights: &[(&str, i32)]) -> Result<Engine, String> {
    let registry = Registry::new()
        .provider(Arc::new(Offer {
            name: "apps",
            domain: "apps",
            delay: Duration::ZERO,
            make: |_| {
                vec![
                    thing("apps", "app:fire", "Firefox"),
                    thing("apps", "app:scatter", "Foo Bar Fox"),
                ]
            },
        }))
        .unwrap()
        .provider(Arc::new(Offer {
            name: "files",
            domain: "files",
            delay: Duration::ZERO,
            make: |_| vec![thing("files", "/f/fire", "firefox-notes.txt")],
        }))
        .unwrap()
        .weights(weights.iter().map(|(d, p)| (d.to_string(), *p)).collect())?;
    Ok(Engine::new(registry))
}

#[test]
fn a_domain_weight_lifts_a_domain_inside_a_class_and_never_across_one() {
    // "fire": Firefox (app) and firefox-notes.txt (file) are both a prefix
    // match; the shorter name covers more, so the app leads by quality.
    let plain = weighted(&[]).unwrap();
    let s = snapshots(&plain, "fire", None, None);
    assert_eq!(labels(&s[0])[0], "Firefox");
    // A file weight big enough lifts the file above the app, same class.
    let heavy = weighted(&[("files", 100)]).unwrap();
    let s = snapshots(&heavy, "fire", None, None);
    assert_eq!(labels(&s[0]), ["firefox-notes.txt", "Firefox"]);
    // But no weight lifts a worse class above a better one: "foo bar fox"
    // only matches "fox" at a word start (class 5), the prefix matches are 3.
    let s = snapshots(&heavy, "fox", None, None);
    assert_eq!(
        labels(&s[0])[0],
        "Foo Bar Fox",
        "word start beats a weighted file's inner match"
    );
    let s2 = snapshots(&weighted(&[("apps", -100)]).unwrap(), "fire", None, None);
    assert_eq!(labels(&s2[0])[0], "firefox-notes.txt");
}

#[test]
fn a_weight_for_an_unknown_domain_or_out_of_range_is_an_error_naming_it() {
    let e = weighted(&[("nope", 5)]).err().unwrap();
    assert!(e.contains("'nope'"), "{e}");
    let e = weighted(&[("apps", 500)]).err().unwrap();
    assert!(e.contains("'apps'") && e.contains("-100 to 100"), "{e}");
}

#[test]
fn doctor_has_a_ranking_line_with_the_model_the_half_life_the_use_and_the_weights() {
    let e = weighted(&[("apps", 40)]).unwrap();
    let line = e
        .doctor()
        .into_iter()
        .find(|c| c.name == "ranking")
        .expect("a ranking check");
    assert!(
        line.detail.contains("model 1")
            && line.detail.contains("30 days")
            && line.detail.contains("0 item(s) with recorded use")
            && line.detail.contains("apps +40"),
        "{}",
        line.detail
    );
    let none = weighted(&[]).unwrap();
    let line = none
        .doctor()
        .into_iter()
        .find(|c| c.name == "ranking")
        .unwrap();
    assert!(
        line.detail.contains("no domain weights set"),
        "{}",
        line.detail
    );
}

#[test]
fn the_cores_own_cap_is_partial_in_both_orders_and_at_the_cap_it_is_not() {
    use manifold_core::Order;
    for (count, partial) in [(5000, false), (5001, true)] {
        let e = Engine::new(
            Registry::new()
                .provider(Arc::new(Offer {
                    name: "many",
                    domain: "many",
                    delay: Duration::ZERO,
                    make: |_| {
                        let n = std::env::var("MANIFOLD_TEST_COUNT")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                        (0..n)
                            .map(|i| thing("many", &format!("m{i:05}"), &format!("item{i}")))
                            .collect()
                    },
                }))
                .unwrap(),
        );
        // The provider reads the count from the environment: one test sets it.
        // SAFETY: this test is the only one that touches the variable.
        unsafe { std::env::set_var("MANIFOLD_TEST_COUNT", count.to_string()) };
        for by in [Order::Ranked, Order::Stable] {
            let outcome = e.query_ordered("item", None, None, by, &Cancel::new(), &|_| {});
            assert_eq!(outcome.partial, partial, "{count} items, {by:?}");
        }
    }
}
