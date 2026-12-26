//! The freedesktop plugin driven through the core engine, over a fake
//! filesystem layout and a fake environment.

use manifold_core::engine::Engine;
use manifold_core::{Cancel, Item, Registry};
use manifold_domains::apps::AppsAdapter;
use manifold_plugin_freedesktop::{DesktopEntries, Env, Process, Settings, register};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            root: tempfile::tempdir().unwrap(),
        };
        for d in ["home/share", "sys1", "sys2", "bin"] {
            std::fs::create_dir_all(w.root.path().join(d).join("applications")).ok();
        }
        std::fs::create_dir_all(w.root.path().join("bin")).unwrap();
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// Write `applications/<id>` under one of home/share, sys1, sys2.
    fn entry(&self, dir: &str, id: &str, body: &str) {
        let path = self.p(dir).join("applications").join(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("[Desktop Entry]\nType=Application\n{body}")).unwrap();
    }

    fn program(&self, name: &str, script: &str) {
        let path = self.p("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn env(&self) -> Env {
        // PATH holds our fake programs plus the real system ones (sh, touch).
        let system = std::env::var("PATH").unwrap_or_default();
        Env {
            home: Some(self.p("home")),
            xdg_data_home: Some(self.p("home/share").display().to_string()),
            xdg_data_dirs: Some(format!(
                "{}:{}",
                self.p("sys1").display(),
                self.p("sys2").display()
            )),
            xdg_current_desktop: Some("Hyprland".into()),
            path: Some(format!("{}:{system}", self.p("bin").display())),
            ..Default::default()
        }
    }

    fn engine(&self, env: Env) -> Engine {
        Engine::new(
            register(Registry::new(), env, &Settings::default())
                .unwrap()
                .adapter(Arc::new(AppsAdapter)),
        )
    }
}

fn list(engine: &Engine, text: &str) -> Vec<Item> {
    let mut items = Vec::new();
    engine.query(text, Some("apps"), None, &Cancel::new(), &mut |batch| {
        items.extend(batch)
    });
    items
}

fn ids(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.id.as_str()).collect()
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn earlier_directories_shadow_later_ones_even_when_hidden() {
    let w = World::new();
    w.entry("sys1", "a.desktop", "Name=A system\nExec=a");
    w.entry("home/share", "a.desktop", "Name=A mine\nExec=a");
    w.entry("sys1", "b.desktop", "Name=B system\nExec=b");
    w.entry("home/share", "b.desktop", "Name=B\nExec=b\nHidden=true");
    w.entry("sys2", "c.desktop", "Name=C\nExec=c");
    w.entry("sys1", "c.desktop", "Name=C first\nExec=c");
    w.entry("sys2", "d.desktop", "Name=D\nExec=d");
    let items = list(&w.engine(w.env()), "");
    let names: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(names, ["A mine", "C first", "D"]);
}

#[test]
fn subdirectories_become_dash_separated_ids() {
    let w = World::new();
    w.entry("sys1", "kde/tool.desktop", "Name=Tool\nExec=tool");
    assert_eq!(ids(&list(&w.engine(w.env()), "")), ["kde-tool.desktop"]);
}

#[test]
fn visibility_rules() {
    let w = World::new();
    w.program("present", "");
    let cases = [
        ("shown", "Name=Shown\nExec=x", true),
        ("nodisplay", "Name=N\nExec=x\nNoDisplay=true", false),
        ("hidden", "Name=H\nExec=x\nHidden=true", false),
        (
            "only-here",
            "Name=O\nExec=x\nOnlyShowIn=GNOME;Hyprland;",
            true,
        ),
        ("only-there", "Name=O\nExec=x\nOnlyShowIn=GNOME;KDE;", false),
        ("not-here", "Name=N\nExec=x\nNotShowIn=Hyprland;", false),
        ("not-there", "Name=N\nExec=x\nNotShowIn=GNOME;", true),
        ("tryexec-ok", "Name=T\nExec=x\nTryExec=present", true),
        ("tryexec-missing", "Name=T\nExec=x\nTryExec=absent", false),
        ("no-exec", "Name=E", false),
        ("no-name", "Exec=x", false),
    ];
    for (id, body, _) in cases {
        w.entry("sys1", &format!("{id}.desktop"), body);
    }
    // Not an application.
    let link = w.p("sys1/applications/link.desktop");
    std::fs::write(link, "[Desktop Entry]\nType=Link\nName=L\nURL=http://x\n").unwrap();

    let items = list(&w.engine(w.env()), "");
    let shown: Vec<&str> = ids(&items);
    for (id, _, visible) in cases {
        assert_eq!(
            shown.contains(&format!("{id}.desktop").as_str()),
            visible,
            "{id}"
        );
    }
    assert!(!shown.contains(&"link.desktop"));
}

#[test]
fn names_are_localised_and_extra_actions_are_offered() {
    let w = World::new();
    w.entry(
        "sys1",
        "f.desktop",
        "Name=Files\nName[de]=Dateien\nComment=Browse\nExec=files %U\nActions=win;\n\n\
         [Desktop Action win]\nName=New window\nExec=files --new-window",
    );
    let mut env = w.env();
    env.lang = Some("de_DE.UTF-8".into());
    let items = list(&w.engine(env), "");
    assert_eq!(items[0].label, "Dateien");
    assert_eq!(items[0].subtitle.as_deref(), Some("Browse"));
    let actions: Vec<_> = items[0].actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(actions, ["launch", "action:win"]);
    // The English name still matches when the locale is German.
    assert_eq!(list(&w.engine(w.env()), "files")[0].label, "Files");
}

#[test]
fn search_is_fuzzy_and_ranks_better_matches_first() {
    let w = World::new();
    w.entry("sys1", "ff.desktop", "Name=Firefox\nExec=x");
    w.entry("sys1", "fr.desktop", "Name=Final Rendering Engine\nExec=x");
    w.entry("sys1", "ch.desktop", "Name=Chromium\nExec=x");
    let items = list(&w.engine(w.env()), "fire");
    assert_eq!(ids(&items), ["ff.desktop", "fr.desktop"]);
}

#[test]
fn launching_starts_the_app_in_its_own_session() {
    let w = World::new();
    let mark = w.p("mark");
    w.entry(
        "sys1",
        "s.desktop",
        &format!(
            "Name=S\nExec=sh -c \"cat /proc/self/stat > {}\"",
            mark.display()
        ),
    );
    let engine = w.engine(w.env());
    engine.act("s.desktop", None, &Default::default()).unwrap();
    wait_for("the app to run", || {
        std::fs::metadata(&mark).is_ok_and(|m| m.len() > 0)
    });
    let session_of = |stat: &str| -> String {
        // Field 6 of /proc/<pid>/stat; the name (field 2) may contain spaces.
        let after_name = stat.rsplit_once(')').unwrap().1;
        after_name.split_whitespace().nth(3).unwrap().to_string()
    };
    let child = session_of(&std::fs::read_to_string(&mark).unwrap());
    let ours = session_of(&std::fs::read_to_string("/proc/self/stat").unwrap());
    assert_ne!(
        child, ours,
        "the app shares our session, so it would die with us"
    );
}

#[test]
fn a_missing_command_is_a_clear_error() {
    let w = World::new();
    w.entry("sys1", "m.desktop", "Name=M\nExec=definitely-not-installed");
    let err = w
        .engine(w.env())
        .act("m.desktop", None, &Default::default())
        .unwrap_err();
    assert!(
        err.contains("command not found: definitely-not-installed"),
        "{err}"
    );
}

#[test]
fn terminal_apps_run_inside_the_terminal_and_vanish_without_one() {
    let w = World::new();
    let mark = w.p("mark");
    w.program(
        "faketerm",
        &format!("printf '%s\\n' \"$@\" > {}", mark.display()),
    );
    w.entry(
        "sys1",
        "t.desktop",
        "Name=T\nExec=htop --tree\nTerminal=true",
    );
    w.entry("sys1", "g.desktop", "Name=G\nExec=gui");

    let mut env = w.env();
    env.terminal = Some("faketerm".into());
    let engine = w.engine(env);
    engine.act("t.desktop", None, &Default::default()).unwrap();
    wait_for("the terminal to run", || {
        std::fs::metadata(&mark).is_ok_and(|m| m.len() > 0)
    });
    assert_eq!(
        std::fs::read_to_string(&mark).unwrap(),
        "-e\nhtop\n--tree\n"
    );

    // No terminal anywhere: only the terminal app loses its launch action.
    let mut env = w.env();
    env.path = Some(w.p("bin/empty").display().to_string());
    std::fs::create_dir_all(w.p("bin/empty")).unwrap();
    let engine = w.engine(env.clone());
    let items = list(&engine, "");
    let launchable: Vec<_> = items
        .iter()
        .filter(|i| !i.actions.is_empty())
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(launchable, ["g.desktop"]);
    assert!(engine.act("t.desktop", None, &Default::default()).is_err());
    let doctor = Process::new(env, None);
    let checks = manifold_core::Integrator::diagnose(&doctor);
    assert_eq!(checks[0].name, "terminal");
    assert!(checks[0].cost.as_deref().unwrap().contains("Terminal=true"));
}

#[test]
fn usage_moves_the_apps_you_run_to_the_top() {
    let w = World::new();
    w.entry("sys1", "a.desktop", "Name=Alpha\nExec=true");
    w.entry("sys1", "b.desktop", "Name=Beta\nExec=true");
    let engine = w.engine(w.env());
    assert_eq!(ids(&list(&engine, "")), ["a.desktop", "b.desktop"]);
    engine.act("b.desktop", None, &Default::default()).unwrap();
    assert_eq!(ids(&list(&engine, "")), ["b.desktop", "a.desktop"]);
}

#[test]
fn new_apps_appear_and_removed_apps_disappear_without_a_restart() {
    let w = World::new();
    w.entry("sys1", "old.desktop", "Name=Old\nExec=x");
    let provider = Arc::new(DesktopEntries::new(w.env()));
    let engine = Engine::new(
        Registry::new()
            .provider(provider.clone())
            .unwrap()
            .adapter(Arc::new(AppsAdapter)),
    );
    assert_eq!(ids(&list(&engine, "")), ["old.desktop"]);

    w.entry("home/share", "new.desktop", "Name=New\nExec=x");
    wait_for("the new app to appear", || list(&engine, "").len() == 2);

    std::fs::remove_file(w.p("sys1/applications/old.desktop")).unwrap();
    wait_for("the old app to go", || {
        ids(&list(&engine, "")) == ["new.desktop"]
    });

    // Our own scanning must not trigger more scanning.
    std::thread::sleep(Duration::from_millis(800));
    let settled = provider.rescans();
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(
        provider.rescans(),
        settled,
        "rescans keep happening with no changes"
    );
}

#[test]
fn doctor_reports_what_was_found() {
    let w = World::new();
    w.entry("sys1", "a.desktop", "Name=A\nExec=x");
    let checks = manifold_core::Provider::diagnose(&DesktopEntries::new(w.env()));
    assert!(
        checks
            .iter()
            .any(|c| c.name == "desktop entries" && c.detail.starts_with("1 apps"))
    );
    let mut env = w.env();
    env.xdg_data_home = Some("/nonexistent".into());
    env.xdg_data_dirs = Some("/also/nonexistent".into());
    let checks = manifold_core::Provider::diagnose(&DesktopEntries::new(env));
    assert!(
        checks
            .iter()
            .any(|c| c.name == "desktop entries" && c.cost.is_some())
    );
}

#[test]
fn a_launched_app_gets_the_clients_environment_and_directory() {
    let w = World::new();
    let (mark, dir) = (w.p("mark"), w.p("client-dir"));
    std::fs::create_dir_all(&dir).unwrap();
    // The program is found on the *client's* PATH, not the daemon's: it exists
    // only in the directory the client names.
    let client_bin = w.p("client-bin");
    std::fs::create_dir_all(&client_bin).unwrap();
    let tool = client_bin.join("client-tool");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\necho \"$FROM_CLIENT $(pwd) ${{DAEMON_ONLY:-unset}}\" > {}\n",
            mark.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    w.entry("sys1", "c.desktop", "Name=C\nExec=client-tool");
    let engine = w.engine(w.env());
    let context = manifold_core::Context {
        env: Some(
            [
                (
                    "PATH".to_string(),
                    format!("{}:/usr/bin:/bin", client_bin.display()),
                ),
                ("FROM_CLIENT".to_string(), "yes".to_string()),
            ]
            .into(),
        ),
        cwd: Some(dir.display().to_string()),
    };
    // Without the context the daemon's PATH is used, and the tool is unknown.
    assert!(engine.act("c.desktop", None, &Default::default()).is_err());
    engine.act("c.desktop", None, &context).unwrap();
    wait_for("the app to run", || {
        std::fs::metadata(&mark).is_ok_and(|m| m.len() > 0)
    });
    let out = std::fs::read_to_string(&mark).unwrap();
    assert_eq!(out.trim(), format!("yes {} unset", dir.display()));
}
