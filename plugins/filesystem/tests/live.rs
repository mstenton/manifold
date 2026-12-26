//! A browsed folder and a watched file are live: what appears or goes away on
//! disk is reported at the watcher's pace, with nothing in the provider
//! polling when nobody watches.

use manifold_core::engine::{Engine, Target, WatchQuery};
use manifold_core::watch::{Event, Hub, Update};
use manifold_core::{Order, Registry};
use manifold_domains::files::FilesAdapter;
use manifold_plugin_filesystem::{Filesystem, Navigate, Settings};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

fn world(root: &std::path::Path) -> (Hub, Arc<Engine>) {
    let fs = Arc::new(Filesystem::new(Settings::new(Some(root.to_path_buf()))));
    let engine = Arc::new(Engine::new(
        Registry::new()
            .provider(fs)
            .unwrap()
            .adapter(Arc::new(FilesAdapter))
            .integrator(Arc::new(Navigate)),
    ));
    let shared = Arc::clone(&engine);
    let hub = Hub::new(move || Arc::clone(&shared));
    hub.attach(&engine);
    (hub, engine)
}

fn watch(hub: &Hub, target: Target) -> (manifold_core::watch::WatchHandle, Receiver<Event>) {
    let (tx, rx) = channel();
    // The provider says "no faster than once a second": ask for that.
    let h = hub
        .watch(target, Duration::from_secs(1), move |e| tx.send(e).is_ok())
        .unwrap();
    (h, rx)
}

fn next(rx: &Receiver<Event>, secs: u64) -> Option<Update> {
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Event::Update(u)) => Some(u),
        Ok(Event::Failed(e)) => panic!("failed: {e}"),
        Err(_) => None,
    }
}

fn names(u: &Update) -> Vec<&str> {
    u.changed.iter().map(|c| c.item.label.as_str()).collect()
}

#[test]
fn a_file_that_appears_in_a_browsed_folder_is_reported_and_one_that_goes_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    std::fs::write(folder.join("one.txt"), "").unwrap();
    let (hub, _engine) = world(&folder);
    let browse = Target::Query(WatchQuery {
        text: String::new(),
        domain: None,
        scope: Some(folder.display().to_string()),
        relation: None,
        order: Order::Stable,
        literal: false,
    });
    let (_h, rx) = watch(&hub, browse);
    let first = next(&rx, 3).unwrap();
    assert_eq!(names(&first), ["one.txt"]);

    std::fs::write(folder.join("two.txt"), "").unwrap();
    let appeared = next(&rx, 4).expect("the new file is reported");
    assert_eq!(names(&appeared), ["two.txt"], "only what is new");
    assert_eq!(appeared.order.as_ref().unwrap().len(), 2);

    std::fs::remove_file(folder.join("one.txt")).unwrap();
    let gone = next(&rx, 4).expect("the removal is reported");
    assert_eq!(gone.removed, [folder.join("one.txt").display().to_string()]);
}

#[test]
fn a_watched_file_is_removed_when_it_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    let file = folder.join("note.txt");
    std::fs::write(&file, "").unwrap();
    let (hub, _engine) = world(&folder);
    let id = file.display().to_string();
    let (_h, rx) = watch(&hub, Target::Items(vec![id.clone()]));
    assert_eq!(names(&next(&rx, 3).unwrap()), ["note.txt"]);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(next(&rx, 4).unwrap().removed, [id]);
}

#[test]
fn a_search_of_the_index_is_not_asked_again_and_nothing_runs_when_nobody_watches() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    std::fs::write(folder.join("one.txt"), "").unwrap();
    let (hub, _engine) = world(&folder);
    let search = Target::Query(WatchQuery {
        text: "one".into(),
        domain: None,
        scope: None,
        relation: None,
        order: Order::Stable,
        literal: false,
    });
    let (h, rx) = watch(&hub, search);
    next(&rx, 5).unwrap();
    std::fs::write(folder.join("one-more.txt"), "").unwrap();
    assert!(next(&rx, 2).is_none(), "an index search is asked once");
    drop(h);
    let end = std::time::Instant::now() + Duration::from_secs(2);
    while hub.threads() > 0 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hub.threads(), 0);
}
