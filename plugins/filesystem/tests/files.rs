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
    assert_eq!(items[3].detail.as_deref(), Some("~"));
    let projects = &items[2];
    assert_eq!(
        projects.properties["path"],
        h.p("Projects").to_str().unwrap()
    );
    assert_eq!(projects.properties["parent"], h.home().to_str().unwrap());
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
    // The detail says where we are, with ~.
    assert_eq!(items[0].detail.as_deref(), Some("~/Projects"));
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
    assert_eq!(items[0].detail.as_deref(), Some("~/Documents/notes"));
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
