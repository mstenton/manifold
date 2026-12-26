//! The open-with relation, end to end through the engine: a file (made by a
//! stand-in provider: this plugin never depends on the filesystem plugin),
//! the freedesktop describer that types it, the apps provider that answers.

use manifold_core::engine::{Engine, Snapshot};
use manifold_core::{Cancel, Candidate, Item, Order, Provider, Query, Registry, Sink};
use manifold_domains::files;
use manifold_plugin_freedesktop::{Env, Settings, register};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Serves any absolute path as a file or folder item.
struct Disk;

impl Provider for Disk {
    fn name(&self) -> &str {
        "disk"
    }
    fn serves(&self, domain: &str) -> bool {
        domain == files::DOMAIN
    }
    /// A fixed set of files: what a search of the disk would find.
    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        if q.relation.is_some() {
            return;
        }
        let names = ["a.rs", "b.txt", "c.png", "d.pdf", "e.unknown", "f.rs.txt"];
        sink.offer(
            names
                .iter()
                .filter_map(|n| {
                    let id = format!("/w/{n}");
                    Some(Candidate::new(self.resolve(&id)?).name(*n))
                })
                .collect(),
        );
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        id.starts_with('/').then(|| {
            let name = id.rsplit('/').next().unwrap();
            files::item(id, id, None, name, None, !name.contains('.'))
        })
    }
    fn rescue(&self, _: &str) -> Option<Candidate> {
        None
    }
}

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["data/mime", "data/applications", "config"] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        std::fs::write(
            w.p("data/mime/globs2"),
            "50:text/x-rust:*.rs\n50:text/plain:*.txt\n50:image/png:*.png\n50:application/pdf:*.pdf\n",
        )
        .unwrap();
        std::fs::write(w.p("data/mime/subclasses"), "text/x-rust text/plain\n").unwrap();
        std::fs::write(
            w.p("data/mime/aliases"),
            "application/x-pdf application/pdf\n",
        )
        .unwrap();
        w.app("viewer.desktop", "Viewer", "application/x-pdf;image/png;");
        w.app("editor.desktop", "Editor", "text/plain;");
        w.app("rusty.desktop", "Rusty", "text/x-rust;");
        w.app("also.desktop", "Also Editor", "text/plain;");
        w
    }

    fn p(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn app(&self, id: &str, name: &str, mimes: &str) {
        std::fs::write(
            self.p("data/applications").join(id),
            format!(
                "[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\nMimeType={mimes}\n"
            ),
        )
        .unwrap();
    }

    fn env(&self) -> Env {
        Env {
            home: Some(self.p("home")),
            xdg_data_home: Some(self.p("data").display().to_string()),
            xdg_data_dirs: Some("/nonexistent".into()),
            xdg_config_home: Some(self.p("config").display().to_string()),
            xdg_config_dirs: Some("/nonexistent".into()),
            ..Env::default()
        }
    }

    fn engine(&self) -> Engine {
        let registry = register(
            Registry::new().provider(Arc::new(Disk)).unwrap(),
            self.env(),
            &Settings::default(),
        )
        .unwrap();
        Engine::new(registry)
    }
}

fn follow(e: &Engine, file: &str, relation: &str, text: &str) -> (Vec<String>, Option<String>) {
    let last = Mutex::new(Snapshot::default());
    let outcome = e.query_relation(
        text,
        None,
        Some(file),
        Some(relation),
        Order::Ranked,
        false,
        &Cancel::new(),
        &|s| *last.lock().unwrap() = s,
    );
    let items = last.into_inner().unwrap().items;
    (items.iter().map(|i| i.id.clone()).collect(), outcome.error)
}

#[test]
fn a_file_lists_the_apps_that_open_it_the_users_choice_first_then_added_then_the_rest() {
    let w = World::new();
    std::fs::write(
        w.p("config/mimeapps.list"),
        "[Default Applications]\ntext/plain=also.desktop;\n\
         [Added Associations]\ntext/x-rust=editor.desktop;\n",
    )
    .unwrap();
    let e = w.engine();
    // A Rust file: the added one (editor) first among its own type's tiers,
    // the default for plain text (also), then what says it opens Rust or text.
    let (ids, error) = follow(&e, "/work/main.rs", "open-with", "");
    assert_eq!(error, None);
    assert_eq!(
        ids,
        ["also.desktop", "editor.desktop", "rusty.desktop"],
        "default (tier 1), added (2), declared (3)"
    );
    // A plain text file: the default first, then the other plain-text app;
    // the Rust-only app is not offered.
    let (ids, _) = follow(&e, "/work/notes.txt", "open-with", "");
    assert_eq!(ids, ["also.desktop", "editor.desktop"]);
}

#[test]
fn an_alias_in_the_apps_list_matches_the_canonical_type_and_text_filters_the_choices() {
    let w = World::new();
    let e = w.engine();
    // The viewer says application/x-pdf; the file's type is application/pdf.
    let (ids, _) = follow(&e, "/work/paper.pdf", "open-with", "");
    assert_eq!(ids, ["viewer.desktop"]);
    let (ids, _) = follow(&e, "/work/main.rs", "open-with", "ed");
    assert!(ids.contains(&"editor.desktop".to_string()), "{ids:?}");
    assert!(!ids.contains(&"rusty.desktop".to_string()), "{ids:?}");
}

#[test]
fn a_removed_association_takes_an_app_off_a_type() {
    let w = World::new();
    std::fs::write(
        w.p("config/mimeapps.list"),
        "[Removed Associations]\ntext/plain=also.desktop;\n",
    )
    .unwrap();
    let (ids, _) = follow(&w.engine(), "/work/notes.txt", "open-with", "");
    assert_eq!(ids, ["editor.desktop"]);
}

#[test]
fn a_file_has_the_relation_only_when_some_app_opens_it_and_a_folder_never() {
    let w = World::new();
    let e = w.engine();
    let relations = |id: &str| -> Vec<String> {
        e.item(id)
            .unwrap()
            .unwrap()
            .relations
            .into_iter()
            .map(|r| r.name)
            .collect()
    };
    assert_eq!(relations("/work/notes.txt"), ["open-with"]);
    assert!(
        relations("/work/readme").is_empty(),
        "no extension, no type"
    );
    let listed = e
        .relations_of("/work/notes.txt", &Cancel::new())
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            listed[0].name.as_str(),
            listed[0].label.as_str(),
            listed[0].kind.as_str()
        ),
        ("open-with", "Open with", "queried")
    );
    let (ids, error) = follow(&e, "/work/a.png", "open-with", "");
    assert_eq!((ids, error), (vec!["viewer.desktop".to_string()], None));
    // A file nothing opens does not have it, and following says so.
    std::fs::write(w.p("data/mime/globs2"), "50:image/x-odd:*.odd\n").unwrap();
    let e = World::engine(&w);
    let (ids, error) = follow(&e, "/work/x.odd", "open-with", "");
    assert!(ids.is_empty() && error.unwrap().contains("no relation 'open-with'"));
}

#[test]
fn installing_an_app_or_choosing_a_default_is_noticed_and_rings_the_bell() {
    let w = World::new();
    let e = w.engine();
    let rang = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r = Arc::clone(&rang);
    e.attach_bells(&move |_| {
        let r = Arc::clone(&r);
        manifold_core::Bell::new(move || {
            r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    });
    let (ids, _) = follow(&e, "/work/a.png", "open-with", "");
    assert_eq!(ids, ["viewer.desktop"]);

    // A new app that opens png.
    w.app("gimp.desktop", "Gimp", "image/png;");
    wait(|| follow(&e, "/work/a.png", "open-with", "").0.len() == 2);
    assert!(
        rang.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the bell rang"
    );

    // The user chooses a default in mimeapps.list.
    std::fs::write(
        w.p("config/mimeapps.list"),
        "[Default Applications]\nimage/png=gimp.desktop;\n",
    )
    .unwrap();
    wait(|| {
        follow(&e, "/work/a.png", "open-with", "")
            .0
            .first()
            .map(String::as_str)
            == Some("gimp.desktop")
    });

    // The mime data changes: a new glob types a new extension.
    std::fs::write(
        w.p("data/mime/globs2"),
        "50:image/png:*.png\n50:image/png:*.pngx\n",
    )
    .unwrap();
    wait(|| follow(&e, "/work/a.pngx", "open-with", "").1.is_none());
}

#[test]
fn an_app_lists_the_files_it_opens_and_the_two_directions_agree() {
    let w = World::new();
    std::fs::write(
        w.p("config/mimeapps.list"),
        "[Default Applications]\nimage/png=editor.desktop;\n[Removed Associations]\ntext/plain=also.desktop;\n",
    )
    .unwrap();
    let e = w.engine();
    let files = [
        "/w/a.rs",
        "/w/b.txt",
        "/w/c.png",
        "/w/d.pdf",
        "/w/e.unknown",
        "/w/f.rs.txt",
    ];
    // Every app: open-with of each file says exactly what opens of each app says.
    for app in ["viewer", "editor", "rusty", "also"] {
        let id = format!("{app}.desktop");
        let item = e.item(&id).unwrap().unwrap();
        assert!(item.relations.iter().any(|r| r.name == "opens"), "{id}");
        let (opened, error) = follow(&e, &id, "opens", "");
        assert_eq!(error, None);
        if app == "viewer" {
            assert_eq!(opened, ["/w/c.png", "/w/d.pdf"], "not vacuous");
        }
        for f in files {
            let apps = follow(&e, f, "open-with", "").0;
            assert_eq!(
                opened.iter().any(|o| o == f),
                apps.contains(&id),
                "{id} and {f}: opens says {opened:?}, open-with says {apps:?}"
            );
        }
    }
}

fn wait(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "the change was never noticed");
        std::thread::sleep(Duration::from_millis(50));
    }
}
