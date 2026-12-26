//! Opening files and folders through the freedesktop plugin's `open`
//! integrator, using a fake opener so nothing real is launched.

use manifold_core::engine::Engine;
use manifold_core::{Integrator, Outcome, Registry};
use manifold_domains::files::{self, FilesAdapter};
use manifold_plugin_freedesktop::{Env, Open, Settings, register};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let s = Setup {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(s.p("bin")).unwrap();
        std::fs::create_dir_all(s.p("docs")).unwrap();
        std::fs::write(s.p("docs/notes.txt"), "hi").unwrap();
        s
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// A program in the private bin that records its arguments, one per line.
    fn program(&self, name: &str) -> PathBuf {
        let path = self.p("bin").join(name);
        let log = self.p(&format!("{name}.log"));
        std::fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        log
    }

    fn env(&self) -> Env {
        Env {
            home: Some(self.p("")),
            path: Some(self.p("bin").display().to_string()),
            // No system data: these tests are about the opener, not the machine's apps.
            xdg_data_home: Some(self.p("no-data").display().to_string()),
            xdg_data_dirs: Some(self.p("no-data").display().to_string()),
            ..Default::default()
        }
    }

    fn engine(&self, opener: Option<&str>) -> Engine {
        let settings = Settings {
            opener: opener.map(String::from),
            ..Default::default()
        };
        Engine::new(
            register(Registry::new(), self.env(), &settings)
                .unwrap()
                .adapter(Arc::new(FilesAdapter)),
        )
    }
}

fn file_item(path: &Path, folder: bool) -> manifold_core::Item {
    let p = path.to_str().unwrap();
    files::item(p, p, None, "x", None, folder)
}

fn wait_for_log(log: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(log)
            && !text.is_empty()
        {
            return text;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("the opener never ran");
}

#[test]
fn open_runs_xdg_open_with_the_path() {
    let s = Setup::new();
    let log = s.program("xdg-open");
    let open = Open::new(s.env(), None);
    let file = file_item(&s.p("docs/notes.txt"), false);
    let action = manifold_core::Action::new("open", "Open");
    assert!(open.can_run(&file, &action));
    assert_eq!(
        open.run(&file, &action, &Default::default()),
        Ok(Outcome::Done)
    );
    assert_eq!(
        wait_for_log(&log),
        format!("{}\n", s.p("docs/notes.txt").display())
    );
    // A folder opens the same way.
    let folder = file_item(&s.p("docs"), true);
    open.run(&folder, &action, &Default::default()).unwrap();
}

#[test]
fn a_configured_opener_wins_and_takes_its_own_arguments() {
    let s = Setup::new();
    s.program("xdg-open");
    let log = s.program("gio");
    let open = Open::new(s.env(), Some("gio open"));
    let file = file_item(&s.p("docs/notes.txt"), false);
    open.run(
        &file,
        &manifold_core::Action::new("open", "Open"),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        wait_for_log(&log),
        format!("open\n{}\n", s.p("docs/notes.txt").display())
    );
    let checks = open.diagnose();
    assert!(checks[0].detail.contains("from config"), "{:?}", checks[0]);
}

#[test]
fn a_missing_configured_opener_falls_back_and_says_so() {
    let s = Setup::new();
    s.program("xdg-open");
    let open = Open::new(s.env(), Some("nonesuch"));
    let checks = open.diagnose();
    assert!(checks[0].detail.contains("from default"), "{:?}", checks[0]);
    assert!(
        checks[0].detail.contains("'nonesuch' was not found"),
        "{:?}",
        checks[0]
    );
}

#[test]
fn without_any_opener_there_is_no_open_action_and_doctor_says_why() {
    let s = Setup::new(); // no xdg-open in the private bin
    let engine = s.engine(None);

    let mut item = file_item(&s.p("docs/notes.txt"), false);
    engine.decorate(&mut item).unwrap();
    assert!(item.actions.is_empty(), "offered: {:?}", item.actions);

    let opener = engine
        .doctor()
        .into_iter()
        .find(|c| c.name == "file opener")
        .unwrap();
    assert_eq!(opener.state, manifold_core::protocol::CheckState::Missing);
    assert!(opener.cost.unwrap().contains("no 'open' action"));
}

#[test]
fn with_an_opener_the_action_is_offered_for_files_and_folders() {
    let s = Setup::new();
    s.program("xdg-open");
    let engine = s.engine(None);
    let mut file = file_item(&s.p("docs/notes.txt"), false);
    let mut folder = file_item(&s.p("docs"), true);
    engine.decorate(&mut file).unwrap();
    engine.decorate(&mut folder).unwrap();
    let ids = |i: &manifold_core::Item| i.actions.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&file), ["open"]);
    // `enter` needs the filesystem plugin's integrator, which isn't loaded here.
    assert_eq!(ids(&folder), ["open"]);
}
