//! The filesystem plugin driven through the core engine over a temporary
//! home folder.

use manifold_core::engine::{Engine, QueryOutcome};
use manifold_core::{Action, Cancel, Context, Integrator, Item, Outcome, Registry};
use manifold_domains::files::FilesAdapter;
use manifold_plugin_filesystem::{Filesystem, Limits, Navigate, Settings};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    /// A small but realistic home folder.
    fn new() -> Self {
        let h = Home {
            dir: tempfile::tempdir().unwrap(),
        };
        for (path, text) in [
            ("Documents/report.txt", ""),
            ("Documents/notes/todo.md", ""),
            ("Projects/manifold/src/main.rs", ""),
            ("Projects/manifold/README.org", ""),
            ("Projects/manifold/target/debug/junk.bin", ""),
            ("Projects/web/app.js", ""),
            ("Projects/web/.gitignore", "build/\n*.log\n"),
            ("Projects/web/build/out.js", ""),
            ("Projects/web/debug.log", ""),
            ("Projects/web/node_modules/pkg/index.js", ""),
            (".config/hypr/hyprland.conf", ""),
            (".cache/thing", ""),
            ("zeta.txt", ""),
        ] {
            h.write(path, text);
        }
        std::os::unix::fs::symlink(h.p("Documents"), h.p("link-to-docs")).unwrap();
        std::os::unix::fs::symlink(h.p("nowhere"), h.p("broken")).unwrap();
        h
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.p(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The home folder itself, without a trailing slash.
    fn home(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    fn settings(&self) -> Settings {
        Settings::new(Some(self.home()))
    }
}

struct Rig {
    fs: Arc<Filesystem>,
    engine: Engine,
}

fn rig(settings: Settings) -> Rig {
    let fs = Arc::new(Filesystem::new(settings));
    let engine = Engine::new(
        Registry::new()
            .provider(fs.clone())
            .unwrap()
            .adapter(Arc::new(FilesAdapter))
            .integrator(Arc::new(Navigate)),
    );
    Rig { fs, engine }
}

impl Rig {
    fn ready(&self) -> &Self {
        assert!(
            self.fs.wait_ready(Duration::from_secs(10)),
            "walk never finished"
        );
        self
    }

    fn query(&self, scope: Option<&str>, text: &str) -> (Vec<Item>, QueryOutcome) {
        let mut items = Vec::new();
        let outcome = self
            .engine
            .query(text, Some("files"), scope, &Cancel::new(), &mut |b| {
                items.extend(b)
            });
        (items, outcome)
    }

    fn search(&self, text: &str) -> Vec<String> {
        labels(&self.query(None, text).0)
    }
}

fn labels(items: &[Item]) -> Vec<String> {
    items.iter().map(|i| i.label.clone()).collect()
}

fn found(rig: &Rig, text: &str, home: &Home, rel: &str) -> bool {
    rig.query(None, text)
        .0
        .iter()
        .any(|i| i.id == home.p(rel).to_str().unwrap())
}

#[test]
fn the_top_level_lists_folders_first_and_hides_dotfiles_and_broken_links() {
    let h = Home::new();
    let r = rig(h.settings());
    let (items, outcome) = r.query(None, "");
    assert_eq!(
        labels(&items),
        ["Documents", "link-to-docs", "Projects", "zeta.txt"]
    );
    assert!(!outcome.partial);
    // A symlink to a folder is a folder. Items are well-formed.
    assert_eq!(items[1].kind, "folder");
    assert_eq!(items[3].kind, "file");
    assert_eq!(items[3].id, h.p("zeta.txt").to_str().unwrap());
    assert_eq!(
        manifold_domains::files::location(&items[3], Some(&h.home())).as_deref(),
        Some("~")
    );
    let projects = &items[2];
    assert_eq!(
        projects.properties["path"],
        h.p("Projects").to_str().unwrap()
    );
    assert_eq!(
        projects.relations,
        [manifold_core::Relation::stored(
            "folder",
            h.home().to_str().unwrap()
        )]
    );
    let ids: Vec<_> = projects.actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, ["enter"], "no opener is loaded in this test");
}

#[test]
fn browsing_inside_a_folder_filters_children_and_shows_dotfiles_only_when_asked() {
    let h = Home::new();
    let r = rig(h.settings());
    let home = h.home();
    let home = home.to_str().unwrap();

    let (items, outcome) = r.query(Some(home), "");
    assert_eq!(
        labels(&items),
        ["Documents", "link-to-docs", "Projects", "zeta.txt"]
    );
    assert_eq!(
        outcome.parent.as_deref(),
        Path::new(home).parent().unwrap().to_str()
    );

    let (items, _) = r.query(Some(home), "zet");
    assert_eq!(labels(&items), ["zeta.txt"]);
    let (items, _) = r.query(Some(home), ".c");
    assert_eq!(labels(&items), [".cache", ".config"]);

    let projects = h.p("Projects");
    let (items, outcome) = r.query(Some(projects.to_str().unwrap()), "");
    assert_eq!(labels(&items), ["manifold", "web"]);
    assert_eq!(outcome.parent.as_deref(), Some(home));
    // Where the item is shows with ~, built from its path (rows carry no text).
    assert_eq!(
        manifold_domains::files::location(&items[0], Some(&h.home())).as_deref(),
        Some("~/Projects")
    );
}

#[test]
fn entering_a_folder_browses_its_path_and_files_cannot_be_entered() {
    let h = Home::new();
    let r = rig(h.settings());
    let folder = h.p("Projects");
    let folder = folder.to_str().unwrap();
    assert_eq!(
        r.engine.act(folder, None, &Default::default()).unwrap(),
        Outcome::Browse(folder.to_string())
    );
    // Through a symlink, the link's own path is browsed.
    let link = h.p("link-to-docs");
    assert_eq!(
        r.engine
            .act(link.to_str().unwrap(), Some("enter"), &Default::default())
            .unwrap(),
        Outcome::Browse(link.to_str().unwrap().to_string())
    );
    let file = h.p("zeta.txt");
    assert!(
        r.engine
            .act(file.to_str().unwrap(), Some("enter"), &Default::default())
            .is_err()
    );
}

#[test]
fn search_finds_nested_files_fuzzily_including_dotfiles() {
    let h = Home::new();
    let r = rig(h.settings());
    r.ready();
    assert_eq!(r.search("hyprland"), ["hyprland.conf"]);
    assert_eq!(r.search("main"), ["main.rs"]);
    assert_eq!(r.search("src/main"), ["main.rs"]);
    assert!(found(&r, "rdme", &h, "Projects/manifold/README.org"));
    assert!(r.search("zzzzqq").is_empty());
    // The folder's own path is shown, relative to home.
    let (items, _) = r.query(None, "todo.md");
    assert_eq!(
        manifold_domains::files::location(&items[0], Some(&h.home())).as_deref(),
        Some("~/Documents/notes")
    );
}

#[test]
fn defaults_gitignore_and_extra_patterns_all_hide_things() {
    let h = Home::new();
    let r = rig(h.settings());
    r.ready();
    for hidden in ["junk", "index.js", "out.js", "debug.log", "thing"] {
        assert!(r.search(hidden).is_empty(), "{hidden} should be ignored");
    }
    assert_eq!(r.search("app.js"), ["app.js"]);

    // Extra patterns from settings add to the defaults.
    let mut settings = h.settings();
    settings.extra_ignore = vec!["Documents/notes".into(), "*.md".into()];
    let r = rig(settings);
    r.ready();
    assert!(r.search("todo.md").is_empty());
    // (the plain word still fuzzy-matches other paths, so be specific)
    assert_eq!(r.search("report"), ["report.txt"]);
}

#[test]
fn a_query_during_the_first_walk_filters_what_is_found_and_says_partial() {
    let h = Home::new();
    let mut settings = h.settings();
    settings.limits = Limits {
        chunk_size: 3,
        chunk_pause: Duration::from_millis(150),
        ..Limits::default()
    };
    let r = rig(settings);
    // Shortly after the start the walk has only begun.
    std::thread::sleep(Duration::from_millis(200));
    let (_, outcome) = r.query(None, "txt");
    assert!(outcome.partial, "the walk was still running");
    // Once it is done the same query is complete, and finds everything.
    r.ready();
    let (items, outcome) = r.query(None, "txt");
    assert!(!outcome.partial);
    assert_eq!(items.len(), 2, "{:?}", labels(&items));
}

#[test]
fn later_queries_and_other_clients_reuse_the_same_walk() {
    let h = Home::new();
    let r = rig(h.settings());
    r.ready();
    assert_eq!(r.fs.walks_started(), 1);
    for text in ["main", "report", "hypr", "zeta", "app"] {
        r.search(text);
    }
    // A second engine sharing the provider stands in for a second client.
    let other = Engine::new(
        Registry::new()
            .provider(r.fs.clone())
            .unwrap()
            .adapter(Arc::new(FilesAdapter)),
    );
    let mut count = 0;
    other.query("main", Some("files"), None, &Cancel::new(), &mut |b| {
        count += b.len()
    });
    assert_eq!(count, 1);
    assert_eq!(r.fs.walks_started(), 1, "a query started another walk");
}

#[test]
fn an_old_walk_is_refreshed_in_the_background_without_blocking_queries() {
    let h = Home::new();
    let mut settings = h.settings();
    settings.limits.refresh_after = Duration::from_millis(200);
    let r = rig(settings);
    r.ready();
    assert_eq!(r.fs.walks_started(), 1);

    h.write("brand-new-file.txt", "");
    std::thread::sleep(Duration::from_millis(300));
    // This query is answered at once from the old list, and starts a refresh.
    let started = Instant::now();
    r.search("brand-new");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(r.fs.walks_started(), 2);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !found(&r, "brand-new", &h, "brand-new-file.txt") {
        assert!(
            Instant::now() < deadline,
            "the refresh never showed the new file"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_spent_time_budget_or_the_entry_limit_means_partial() {
    let h = Home::new();
    let mut settings = h.settings();
    settings.limits.query_budget = Duration::ZERO;
    let r = rig(settings);
    r.ready();
    assert!(r.query(None, "main").1.partial);

    let mut settings = h.settings();
    settings.limits.max_entries = 5;
    settings.limits.chunk_size = 2;
    let r = rig(settings);
    r.ready();
    assert!(r.query(None, "main").1.partial, "the index was cut short");
    let checks = manifold_core::Provider::diagnose(&*r.fs);
    assert!(
        checks.iter().any(|c| c.detail.contains("-entry limit")),
        "{checks:?}"
    );
}

/// Which files a search returned, as paths relative to the home folder.
fn ids_of(items: &[Item]) -> Vec<String> {
    items.iter().map(|i| i.id.clone()).collect()
}

#[test]
fn a_cut_is_partial_at_201_matches_and_not_at_200_or_199() {
    for (count, cut) in [(199, false), (200, false), (201, true)] {
        let h = Home::new();
        for n in 0..count {
            h.write(&format!("bulk/item{n:04}.txt"), "");
        }
        let r = rig(h.settings());
        r.ready();
        let (items, outcome) = r.query(None, "item");
        assert_eq!(items.len(), count.min(200), "{count} matches");
        assert_eq!(outcome.partial, cut, "{count} matches: partial");
    }
}

#[test]
fn a_late_exact_hit_beats_earlier_scattered_ones() {
    let h = Home::new();
    for n in 0..300 {
        // These all match "zq" only as a word start inside a longer name.
        h.write(&format!("bulk/aa-zq{n:04}.txt"), "");
    }
    h.write("zzz/zq", "");
    let r = rig(h.settings());
    r.ready();
    let (items, outcome) = r.query(None, "zq");
    assert_eq!(items.len(), 200);
    assert!(outcome.partial);
    assert!(
        items.iter().any(|i| i.id.ends_with("/zzz/zq")),
        "the exact name must survive the cut, wherever the walk met it"
    );
}

#[test]
fn which_hits_survive_the_cut_does_not_depend_on_the_order_roots_are_walked() {
    let h = Home::new();
    for n in 0..150 {
        h.write(&format!("one/item{n:04}.txt"), "");
        h.write(&format!("two/item{n:04}.txt"), "");
    }
    let run = |roots: [&str; 2]| {
        let mut settings = h.settings();
        settings.roots = roots.iter().map(|r| h.p(r)).collect();
        let r = rig(settings);
        r.ready();
        let (items, outcome) = r.query(None, "item");
        assert!(outcome.partial);
        let mut ids = ids_of(&items);
        ids.sort();
        ids
    };
    let forward = run(["one", "two"]);
    assert_eq!(forward.len(), 200);
    assert_eq!(forward, run(["two", "one"]), "same set, either way round");
}

#[test]
fn the_walk_is_shallow_first_so_a_cut_short_index_keeps_what_people_look_for() {
    let h = Home::new();
    for n in 0..10 {
        h.write(&format!("shallowfile{n}.txt"), "");
    }
    for n in 0..50 {
        h.write(&format!("deep/a/b/c/d/e/f/zz-deepfile{n}.txt"), "");
    }
    let mut settings = h.settings();
    settings.limits.max_entries = 30;
    settings.limits.chunk_size = 5;
    let r = rig(settings);
    r.ready();
    assert_eq!(r.search("shallowfile").len(), 10);
    assert!(
        r.search("zz-deepfile").len() < 50,
        "the deep files were not cut"
    );
}

#[test]
fn a_cancelled_query_returns_at_once_with_nothing() {
    let h = Home::new();
    let r = rig(h.settings());
    r.ready();
    let cancel = Cancel::new();
    cancel.cancel();
    let mut count = 0;
    let started = Instant::now();
    r.engine
        .query("main", Some("files"), None, &cancel, &mut |b| {
            count += b.len()
        });
    assert_eq!(count, 0);
    assert!(started.elapsed() < Duration::from_millis(200));
}

#[test]
fn awkward_entries_are_skipped_without_trouble() {
    let h = Home::new();
    // A name that isn't valid UTF-8, and a folder we can't read.
    let bad = std::ffi::OsStr::from_bytes(b"bad-\xff-name.txt");
    std::fs::write(h.home().join(bad), "").unwrap();
    std::fs::create_dir_all(h.p("locked")).unwrap();
    std::fs::write(h.p("locked/secret.txt"), "").unwrap();
    std::fs::set_permissions(
        h.p("locked"),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();

    let r = rig(h.settings());
    r.ready();
    assert!(r.search("bad-").is_empty());
    assert!(!r.query(None, "").0.iter().any(|i| i.label.contains("bad-")));
    assert_eq!(r.search("report"), ["report.txt"], "search still works");

    // Put it back so the temporary folder can be removed.
    std::fs::set_permissions(
        h.p("locked"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
}

#[test]
fn resolve_and_parent_work_for_any_absolute_path() {
    let h = Home::new();
    let r = rig(h.settings());
    let file = h.p("zeta.txt");
    let file = file.to_str().unwrap();
    use manifold_core::Provider;
    let item = r.fs.resolve(file).unwrap();
    assert_eq!(item.kind, "file");
    assert!(r.fs.resolve("relative/path").is_none());
    assert!(r.fs.resolve(h.p("nothing").to_str().unwrap()).is_none());
    assert_eq!(r.fs.parent(file).as_deref(), h.home().to_str());
    assert_eq!(r.fs.parent("/"), None);
}

#[test]
fn doctor_describes_the_walk_and_a_missing_home() {
    let h = Home::new();
    let r = rig(h.settings());
    r.ready();
    use manifold_core::Provider;
    let checks = r.fs.diagnose();
    assert_eq!(checks[0].name, "file index");
    assert!(
        checks[0].detail.contains("entries, walked in"),
        "{:?}",
        checks[0]
    );

    let none = Filesystem::new(Settings::new(None));
    let checks = none.diagnose();
    assert_eq!(checks[0].name, "file search");
    assert!(checks[0].cost.as_deref().unwrap().contains("no files"));
}

/// Can open any file, so a result that was decorated shows an `open` action.
struct Opener;

impl Integrator for Opener {
    fn name(&self) -> &str {
        "opener"
    }
    fn can_run(&self, _: &Item, action: &Action) -> bool {
        action.id == "open"
    }
    fn run(&self, _: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        Ok(Outcome::Done)
    }
}

#[test]
fn one_file_under_overlapping_or_repeated_roots_is_one_item_and_the_same_as_item() {
    let h = Home::new();
    h.write("work/src/main.rs", "");
    h.write("work/readme.txt", "");
    for roots in [
        vec!["work", "work/src"],
        vec!["work/src", "work"],
        vec!["work", "work"],
        vec!["work", "work/src", "work/src", "work"],
    ] {
        let mut settings = h.settings();
        settings.roots = roots.iter().map(|r| h.p(r)).collect();
        let fs = Arc::new(Filesystem::new(settings));
        let engine = Engine::new(
            Registry::new()
                .provider(fs.clone())
                .unwrap()
                .adapter(Arc::new(FilesAdapter))
                .integrator(Arc::new(Opener)),
        );
        assert!(fs.wait_ready(Duration::from_secs(10)));
        let mut items = Vec::new();
        engine.query("main.rs", Some("files"), None, &Cancel::new(), &mut |b| {
            items.extend(b)
        });
        assert_eq!(items.len(), 1, "{roots:?}: {:?}", ids_of(&items));
        assert!(
            items[0].actions.iter().any(|a| a.id == "open"),
            "{roots:?}: the one result has its actions"
        );
        let looked_up = engine.item(&items[0].id).unwrap().unwrap();
        assert_eq!(
            items[0], looked_up,
            "{roots:?}: the result is what `item` gives"
        );
    }
}

#[test]
fn a_file_found_through_both_roots_keeps_the_better_match() {
    // Under /work the path is src/main.rs; under /work/src it is main.rs.
    // "src/main" only matches the first; "main.rs" matches both, best by name.
    let h = Home::new();
    h.write("work/src/main.rs", "");
    let mut settings = h.settings();
    settings.roots = vec![h.p("work"), h.p("work/src")];
    let fs = Arc::new(Filesystem::new(settings));
    let engine = Engine::new(Registry::new().provider(fs.clone()).unwrap());
    assert!(fs.wait_ready(Duration::from_secs(10)));
    for text in ["src/main", "main.rs"] {
        let mut items = Vec::new();
        engine.query(text, Some("files"), None, &Cancel::new(), &mut |b| {
            items.extend(b)
        });
        assert_eq!(items.len(), 1, "{text}");
    }
}

/// A rig whose usage the test controls.
fn rig_with_use(settings: Settings, usage: &Arc<manifold_core::Usage>) -> Rig {
    let fs = Arc::new(Filesystem::new(settings));
    let engine = Engine::new(
        Registry::new()
            .provider(fs.clone())
            .unwrap()
            .adapter(Arc::new(FilesAdapter))
            .integrator(Arc::new(Opener))
            .usage(Arc::clone(usage)),
    );
    Rig { fs, engine }
}

fn ordered(
    rig: &Rig,
    by: manifold_core::Order,
    domain: Option<&str>,
    scope: Option<&str>,
    text: &str,
) -> (Vec<Item>, QueryOutcome) {
    let seen = std::sync::Mutex::new(Vec::new());
    let outcome = rig
        .engine
        .query_ordered(text, domain, scope, by, &Cancel::new(), &|s| {
            *seen.lock().unwrap() = s.items
        });
    (seen.into_inner().unwrap(), outcome)
}

#[test]
fn a_used_file_beyond_the_cut_reaches_a_ranked_list_and_not_a_stable_one() {
    use manifold_core::Order::{Ranked, Stable};
    let h = Home::new();
    for n in 0..300 {
        h.write(&format!("bulk/item{n:04}.txt"), "");
    }
    // The cut keeps the 200 that sort first by path; 0299 is far beyond it,
    // and 0001 is inside it.
    let (beyond, inside) = (h.p("bulk/item0299.txt"), h.p("bulk/item0001.txt"));
    let usage = Arc::new(manifold_core::Usage::in_memory());
    for _ in 0..5 {
        usage.record(beyond.to_str().unwrap());
        usage.record(inside.to_str().unwrap());
    }
    let r = rig_with_use(h.settings(), &usage);
    r.ready();

    let (stable, outcome) = ordered(&r, Stable, None, None, "item");
    assert!(outcome.partial);
    assert!(
        !ids_of(&stable).contains(&beyond.to_string_lossy().into_owned()),
        "stable reads no use"
    );

    let (ranked, outcome) = ordered(&r, Ranked, None, None, "item");
    assert!(outcome.partial, "the list is still a cut");
    let ids = ids_of(&ranked);
    let beyond_id = beyond.to_string_lossy().into_owned();
    let inside_id = inside.to_string_lossy().into_owned();
    assert_eq!(
        ids.iter().filter(|i| **i == beyond_id).count(),
        1,
        "rescued"
    );
    assert_eq!(
        ids.iter().filter(|i| **i == inside_id).count(),
        1,
        "one item, not two"
    );
    assert_eq!(ids.len(), 201, "the shortlist plus the one that was cut");
    // Used, so it ranks above unused ones of the same match.
    assert!(
        ids.iter().position(|i| *i == beyond_id)
            < ids.iter().position(|i| i.ends_with("item0100.txt"))
    );
    // A rescued item is decorated like any other.
    let found = ranked.iter().find(|i| i.id == beyond_id).unwrap();
    assert!(found.actions.iter().any(|a| a.id == "open"));
    assert_eq!(found, &r.engine.item(&beyond_id).unwrap().unwrap());
}

#[test]
fn a_used_id_that_is_gone_outside_every_root_or_ignored_is_skipped() {
    use manifold_core::Order::Ranked;
    let h = Home::new();
    h.write("bulk/item-live.txt", "");
    h.write("bulk/item-doomed.txt", "");
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("item-outside.txt"), "").unwrap();
    let usage = Arc::new(manifold_core::Usage::in_memory());
    let doomed = h.p("bulk/item-doomed.txt");
    let ignored = [
        h.p("Projects/web/build/item-built.js"),
        h.p("Projects/web/node_modules/pkg/item-dep.js"),
    ];
    for p in &ignored {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "").unwrap();
    }
    let used: Vec<PathBuf> = [
        doomed.clone(),
        outside.path().join("item-outside.txt"),
        h.p("bulk/item-never-existed.txt"),
    ]
    .into_iter()
    .chain(ignored.iter().cloned())
    .collect();
    for p in &used {
        usage.record(p.to_str().unwrap());
    }
    let r = rig_with_use(h.settings(), &usage);
    r.ready();
    std::fs::remove_file(&doomed).unwrap(); // deleted after the walk saw it
    let (items, _) = ordered(&r, Ranked, None, None, "item");
    let ids = ids_of(&items);
    // (The search of a walk that is a few seconds old still lists the file
    // deleted a moment ago; that is the index, not the rescue. Everything else
    // here is only reachable by the rescue, and none of it is.)
    for p in used.iter().filter(|p| **p != doomed) {
        assert!(
            !ids.contains(&p.to_string_lossy().into_owned()),
            "{p:?} must not be rescued: {ids:?}"
        );
    }
    assert!(ids.iter().any(|i| i.ends_with("item-live.txt")), "{ids:?}");
    assert_eq!(
        usage.entries(),
        used.len(),
        "the usage entries are left alone"
    );
    // And describe says so directly.
    use manifold_core::Provider;
    for p in &used {
        assert!(r.fs.rescue(p.to_str().unwrap()).is_none(), "{p:?}");
    }
    assert!(
        r.fs.rescue(h.p("bulk/item-live.txt").to_str().unwrap())
            .is_some()
    );
}

#[test]
fn rescue_stays_inside_the_domain_and_the_scope_the_query_targets() {
    use manifold_core::Order::Ranked;
    let h = Home::new();
    for n in 0..5 {
        h.write(&format!("bulk/item{n}.txt"), "");
        h.write(&format!("other/item{n}.txt"), "");
    }
    let usage = Arc::new(manifold_core::Usage::in_memory());
    let elsewhere = h.p("other/item3.txt");
    usage.record(elsewhere.to_str().unwrap());
    let r = rig_with_use(h.settings(), &usage);
    r.ready();
    let elsewhere = elsewhere.to_string_lossy().into_owned();

    // Inside a folder, the listing is the whole answer: nothing from outside it.
    let scope = h.p("bulk");
    let (items, _) = ordered(
        &r,
        Ranked,
        Some("files"),
        Some(scope.to_str().unwrap()),
        "item",
    );
    assert_eq!(items.len(), 5);
    assert!(
        items
            .iter()
            .all(|i| i.id.starts_with(scope.to_str().unwrap())),
        "{:?}",
        ids_of(&items)
    );
    // A query limited to another domain asks no one that does not serve it.
    let (items, _) = ordered(&r, Ranked, Some("apps"), None, "item");
    assert!(items.is_empty(), "{:?}", ids_of(&items));
    // With nothing typed there is no search to rescue for: just the listing.
    let (items, _) = ordered(&r, Ranked, Some("files"), None, "");
    assert!(!ids_of(&items).contains(&elsewhere), "{:?}", ids_of(&items));
    // And the plain search does find it, once, since it matched anyway.
    let (items, outcome) = ordered(&r, Ranked, None, None, "item");
    assert_eq!(
        ids_of(&items).iter().filter(|i| **i == elsewhere).count(),
        1
    );
    assert!(!outcome.partial, "ten matches fit; nothing was cut");
}

#[test]
fn the_root_has_a_label_and_the_parent_of_a_top_folder_resolves() {
    use manifold_core::Provider;
    let h = Home::new();
    let r = rig(h.settings());
    let root = r.fs.resolve("/").expect("/ resolves");
    assert_eq!((root.label.as_str(), root.id.as_str()), ("/", "/"));
    assert_eq!(r.fs.parent("/tmp").as_deref(), Some("/"));
    assert!(
        r.fs.resolve(&r.fs.parent("/tmp").unwrap()).is_some(),
        "following the parent works"
    );
    assert_eq!(r.fs.parent("/"), None);
    // Through the engine too, as `item /` and a scoped query use it.
    assert_eq!(r.engine.item("/").unwrap().unwrap().label, "/");
    let (items, outcome) = r.query(Some("/"), "");
    assert!(
        outcome.error.is_none() && !items.is_empty(),
        "{:?}",
        outcome.error
    );
}

#[test]
fn an_unreadable_folder_is_an_error_that_names_it_and_doctor_counts_it() {
    use std::os::unix::fs::PermissionsExt;
    let h = Home::new();
    h.write("locked/secret.txt", "");
    h.write("fine/ok.txt", "");
    let locked = h.p("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        // Root can read a mode-000 folder; there is nothing to show.
        eprintln!("skipped: this user can read a mode-000 folder");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let r = rig(h.settings());
    r.ready();
    let (items, outcome) = r.query(Some(locked.to_str().unwrap()), "");
    let restore =
        || std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = outcome.error.clone().unwrap_or_default();
    let checks = manifold_core::Provider::diagnose(&*r.fs);
    let readable = r.query(Some(h.p("fine").to_str().unwrap()), "");
    restore();
    assert!(items.is_empty());
    assert!(
        error.contains("cannot read")
            && error.contains("locked")
            && error.contains("permission denied"),
        "{error}"
    );
    // A readable folder is still just a listing; a file is not a folder to list.
    assert!(readable.1.error.is_none() && readable.0.len() == 1);
    let index = checks.iter().find(|c| c.name == "file index").unwrap();
    assert!(
        index.detail.contains("1 folder(s) could not be read"),
        "{}",
        index.detail
    );
    assert_eq!(index.state, manifold_core::protocol::CheckState::Degraded);
}

#[test]
fn deliberate_exclusions_are_not_errors_or_counted() {
    let h = Home::new(); // has a broken link and a symlinked folder
    let r = rig(h.settings());
    r.ready();
    let checks = manifold_core::Provider::diagnose(&*r.fs);
    let index = checks.iter().find(|c| c.name == "file index").unwrap();
    assert!(
        !index.detail.contains("could not be read"),
        "{}",
        index.detail
    );
    let (items, outcome) = r.query(Some(h.home().to_str().unwrap()), "");
    assert!(outcome.error.is_none() && !outcome.partial);
    assert!(!items.iter().any(|i| i.label == "broken"));
}

#[test]
fn the_entry_limit_holds_for_the_last_short_chunk_too() {
    // Seven entries, limit five, chunk four: 0.3.3 kept all seven and did not
    // say the walk was cut.
    let only = Home {
        dir: tempfile::tempdir().unwrap(),
    };
    for n in 0..7 {
        only.write(&format!("x{n}"), "");
    }
    let mut settings = only.settings();
    settings.limits.max_entries = 5;
    settings.limits.chunk_size = 4;
    let r = rig(settings);
    r.ready();
    let (items, outcome) = r.query(None, "x");
    assert_eq!(items.len(), 5, "no more than the limit are indexed");
    assert!(outcome.partial, "and the list says it was cut");
}

#[test]
fn a_walk_that_ends_exactly_at_the_limit_was_not_cut() {
    let only = Home {
        dir: tempfile::tempdir().unwrap(),
    };
    for n in 0..5 {
        only.write(&format!("x{n}"), "");
    }
    for chunk_size in [2, 4, 5, 6] {
        let mut settings = only.settings();
        settings.limits.max_entries = 5;
        settings.limits.chunk_size = chunk_size;
        let r = rig(settings);
        r.ready();
        let (items, outcome) = r.query(None, "x");
        assert_eq!(items.len(), 5, "chunk {chunk_size}");
        assert!(!outcome.partial, "chunk {chunk_size}: nothing was left out");
    }
}

/// A stand-in app (`app:x`) with the relation `opens`, whose filter is the
/// one given: what a describer would make.
struct Opens(manifold_core::Filter);

impl manifold_core::Provider for Opens {
    fn name(&self) -> &str {
        "stand-in"
    }
    fn serves(&self, domain: &str) -> bool {
        domain == "apps"
    }
    fn query(&self, _: &manifold_core::Query, _: &Cancel, _: &mut manifold_core::Sink) {}
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "app:x").then(|| Item::new(id, "apps", "app", "x"))
    }
}

impl manifold_core::Describer for Opens {
    fn name(&self) -> &str {
        "stand-in describer"
    }
    fn listed(&self, item: &Item) -> manifold_core::Described {
        let mut said = manifold_core::Described::default();
        if item.domain == "apps" {
            said.relations
                .push(manifold_core::Relation::queried("opens"));
        }
        said
    }
    fn relations(&self) -> Vec<manifold_core::RelationSpec> {
        vec![manifold_core::RelationSpec::new(
            "opens",
            "Opens",
            manifold_core::Answer::Filter {
                domain: "files".into(),
            },
        )]
    }
    fn filter(&self, _: &Item, _: &str) -> Option<manifold_core::Filter> {
        Some(self.0.clone())
    }
}

/// What `app:x` opens under `test`, asked of the real filesystem provider
/// through the engine: the items, and whether it says the list was cut.
fn filtered(
    r: &Rig,
    text: &str,
    cancel: &Cancel,
    test: manifold_core::Filter,
) -> (Vec<Item>, bool) {
    let opens = Arc::new(Opens(test));
    let engine = Engine::new(
        Registry::new()
            .provider(r.fs.clone())
            .unwrap()
            .provider(opens.clone())
            .unwrap()
            .describer(opens)
            .unwrap(),
    );
    let items = std::sync::Mutex::new(Vec::new());
    let outcome = engine.query_relation(
        text,
        None,
        Some("app:x"),
        Some("opens"),
        manifold_core::Order::Stable,
        false,
        cancel,
        &|s| *items.lock().unwrap() = s.items,
    );
    assert_eq!(outcome.error, None);
    (items.into_inner().unwrap(), outcome.partial)
}

#[test]
fn a_filter_is_applied_to_every_entry_before_anything_is_built_and_empty_text_still_searches() {
    let h = Home::new();
    for n in 0..300 {
        h.write(&format!("bulk/a{n:03}.txt"), "");
        h.write(&format!("bulk/b{n:03}.rs"), "");
    }
    let r = rig(h.settings());
    r.ready();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let only_rust = manifold_core::Filter::new(move |s| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        s.kind == "file" && s.name.ends_with(".rs")
    });
    let (items, partial) = filtered(&r, "", &Cancel::new(), only_rust);
    // 300 pass, 200 are kept (the cap), and it says it cut.
    assert_eq!(items.len(), 200);
    assert!(partial);
    assert!(
        items.iter().all(|i| i.label.ends_with(".rs")),
        "{:?}",
        labels(&items)
    );
    // Every entry of the walk was tested (the walk holds more than the bulk).
    assert!(seen.load(std::sync::atomic::Ordering::SeqCst) >= 600);
    // Text narrows what passes.
    let only_rust = manifold_core::Filter::new(|s| s.name.ends_with(".rs"));
    let (items, partial) = filtered(&r, "b007", &Cancel::new(), only_rust);
    assert_eq!(labels(&items), ["b007.rs"]);
    assert!(!partial);
}

#[test]
fn a_cancel_stops_a_filtered_search_within_a_chunk_of_it() {
    let h = Home::new();
    for d in 0..20 {
        for n in 0..500 {
            h.write(&format!("many/d{d:02}/f{n:03}.txt"), "");
        }
    }
    let r = rig(h.settings());
    r.ready();
    let cancel = Cancel::new();
    let stop = cancel.clone();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let started = Instant::now();
    let (items, _) = filtered(
        &r,
        "",
        &cancel,
        manifold_core::Filter::new(move |_| {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 100 {
                stop.cancel();
            }
            true
        }),
    );
    let seen = seen.load(std::sync::atomic::Ordering::SeqCst);
    // A chunk is 2048 entries; the pass notices at the next one, and offers nothing.
    assert!(
        seen <= 100 + 2048 + 1,
        "{seen} entries tested after the cancel"
    );
    assert!(items.is_empty());
    assert!(started.elapsed() < Duration::from_secs(1));
}
