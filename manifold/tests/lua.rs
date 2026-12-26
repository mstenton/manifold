//! Lua configuration through the real binary: a private home and config
//! folder, a real daemon, the real CLI, and fake programs that record how
//! they were run.

mod common;

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in [
            "run",
            "state",
            "data/applications",
            "bin",
            "config/manifold",
        ] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        for f in [
            "home/Documents/report.txt",
            "home/Projects/manifold/src/main.rs",
            "home/zeta.txt",
        ] {
            std::fs::create_dir_all(w.p(f).parent().unwrap()).unwrap();
            std::fs::write(w.p(f), "").unwrap();
        }
        // Each fake program appends its arguments, one per line, to a file
        // named after it, so a test can see exactly what was run.
        for program in ["xdg-open", "editor", "myopen"] {
            let path = w.p(&format!("bin/{program}"));
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\n",
                    w.p(&format!("ran-{program}")).display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn init(&self, lua: &str) {
        std::fs::write(self.p("config/manifold/init.lua"), lua).unwrap();
    }

    fn manifold(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_manifold"))
            .args(args)
            .env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", self.p("bin"))
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.manifold(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.manifold(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn failed(&self, args: &[&str]) -> String {
        let out = self.manifold(args);
        assert!(!out.status.success(), "{args:?} should have failed");
        String::from_utf8(out.stderr).unwrap()
    }

    fn doctor(&self) -> String {
        self.ok(&["doctor"])
    }

    /// What a fake program was given, once it has run.
    fn ran(&self, program: &str) -> String {
        let file = self.p(&format!("ran-{program}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&file)
                && !text.is_empty()
            {
                return text;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("{program} never ran");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Shut the daemon down, then kill whatever the test left running.
        common::reap(&self.p("run"));
    }
}

fn ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

/// Every action an item offers: a row of a list holds only the default one,
/// so ask for the item itself.
fn all_action_ids(w: &World, row: &Value) -> Vec<String> {
    let full = w.json(&["item", row["id"].as_str().unwrap(), "--json"]);
    action_ids(&full).into_iter().map(String::from).collect()
}

fn action_ids(item: &Value) -> Vec<&str> {
    item["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect()
}

const PROJECT_FOLDER: &str = r#"
manifold.item{ id = "proj:manifold", label = "Manifold project", domain = "files",
               type = "folder", properties = { path = "~/Projects/manifold" } }
"#;

#[test]
fn a_folder_item_from_lua_is_listed_found_entered_and_opened() {
    let w = World::new();
    w.init(&format!(
        "{PROJECT_FOLDER}\nmanifold.settings{{ opener = 'myopen' }}"
    ));
    let list = w.json(&["list", "files", "--json"]);
    assert_eq!(ids(&list)[0], "proj:manifold", "declared items come first");
    let item = &list["items"][0];
    assert_eq!(item["type"], "folder");
    assert_eq!(
        all_action_ids(&w, item),
        ["enter", "open"],
        "same actions as any folder"
    );

    let found = w.json(&["search", "manifold project", "--json"]);
    assert!(ids(&found).contains(&"proj:manifold".to_string()));

    // Entering returns the folder's path, so the client browses the real place.
    let home_folder = w.p("home/Projects/manifold");
    let out = w.ok(&["act", "proj:manifold"]);
    assert_eq!(out, format!("browse: {}\n", home_folder.display()));
    let inside = w.json(&[
        "list",
        "files",
        "--in",
        home_folder.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        ids(&inside),
        [home_folder.join("src").display().to_string()]
    );

    // The opener comes from settings, not xdg-open.
    w.ok(&["act", "proj:manifold", "open"]);
    assert_eq!(w.ran("myopen"), format!("{}\n", home_folder.display()));
}

#[test]
fn an_action_rule_runs_its_command_on_matching_items_only() {
    let w = World::new();
    w.init(
        r#"manifold.action{ id = "edit", label = "Edit",
             applies_to = { domain = "files", type = "file" },
             run = { "editor", "--", "{path}", "{label}" } }"#,
    );
    let report = w.p("home/Documents/report.txt");
    let top = w.json(&[
        "list",
        "files",
        "--in",
        w.p("home/Documents").to_str().unwrap(),
        "--json",
    ]);
    let file = &top["items"][0];
    assert_eq!(
        all_action_ids(&w, file),
        ["open", "edit"],
        "a rule never becomes the default"
    );
    let full = w.json(&["item", file["id"].as_str().unwrap(), "--json"]);
    assert_eq!(full["actions"][1]["label"], "Edit");

    w.ok(&["act", report.to_str().unwrap(), "edit"]);
    assert_eq!(
        w.ran("editor"),
        format!("--\n{}\nreport.txt\n", report.display())
    );

    // A folder is not a file: no edit.
    let err = w.failed(&["act", w.p("home/Documents").to_str().unwrap(), "edit"]);
    assert!(err.contains("no action 'edit'"), "{err}");
}

#[test]
fn a_rule_with_a_built_in_id_is_an_error_unless_it_says_it_replaces_it() {
    let w = World::new();
    let report = w.p("home/Documents/report.txt");
    // Without `replaces` the clash is named, nothing runs, and doctor says so.
    w.init(
        r#"manifold.action{ id = "open", label = "Open in editor",
             applies_to = { domain = "files", type = "file" }, run = { "editor", "{path}" } }"#,
    );
    let err = w.failed(&["act", report.to_str().unwrap()]);
    assert!(
        err.contains("'open'") && err.contains("'files'") && err.contains("'lua actions'"),
        "{err}"
    );
    assert!(!w.p("ran-editor").exists() && !w.p("ran-xdg-open").exists());
    assert!(w.doctor().contains("'lua actions'"));

    // With it, the rule takes open's place and open's default status.
    w.init(
        r#"manifold.action{ id = "open-editor", label = "Open in editor", replaces = "open",
             applies_to = { domain = "files", type = "file" }, run = { "editor", "{path}" } }"#,
    );
    w.ok(&["reload"]);
    w.ok(&["act", report.to_str().unwrap()]);
    assert_eq!(w.ran("editor"), format!("{}\n", report.display()));
    assert!(
        !w.p("ran-xdg-open").exists(),
        "the built-in open did not run"
    );
    // doctor lists the replacement; folders keep the built-in open.
    let doctor = w.doctor();
    assert!(doctor.contains("'open-editor' replaces 'open'"), "{doctor}");
    let list = w.json(&["list", "files", "--json"]);
    let docs = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["label"] == "Documents")
        .unwrap();
    assert_eq!(all_action_ids(&w, docs), ["enter", "open"]);
}

#[test]
fn a_rule_is_the_default_only_when_it_says_so_and_two_defaults_are_an_error() {
    let w = World::new();
    let report = w.p("home/Documents/report.txt");
    // A plain rule never becomes the default, wherever it is listed.
    w.init(
        r#"manifold.action{ id = "edit", label = "Edit",
             applies_to = { domain = "files", type = "file" }, run = { "editor", "{path}" } }"#,
    );
    w.ok(&["act", report.to_str().unwrap()]);
    assert_eq!(w.ran("xdg-open"), format!("{}\n", report.display()));
    assert!(!w.p("ran-editor").exists());

    // One that says default = true, replacing the default, is fine...
    w.init(
        r#"manifold.action{ id = "edit", label = "Edit", default = true, replaces = "open",
             applies_to = { domain = "files", type = "file" }, run = { "editor", "{path}" } }"#,
    );
    w.ok(&["reload"]);
    w.ok(&["act", report.to_str().unwrap()]);
    assert_eq!(w.ran("editor"), format!("{}\n", report.display()));

    // ...but a second default beside the built-in one is refused, naming both.
    w.init(
        r#"manifold.action{ id = "edit", label = "Edit", default = true,
             applies_to = { domain = "files", type = "file" }, run = { "editor", "{path}" } }"#,
    );
    w.ok(&["reload"]);
    let err = w.failed(&["act", report.to_str().unwrap()]);
    assert!(
        err.contains("two default") && err.contains("'files'") && err.contains("'lua actions'"),
        "{err}"
    );
}

#[test]
fn terminal_in_a_run_command_is_the_terminal_setting() {
    let w = World::new();
    w.init(
        r#"manifold.settings{ terminal = "editor --in-terminal" }
           manifold.action{ id = "edit", label = "Edit",
             applies_to = { domain = "files", type = "file" },
             run = { "{terminal}", "nvim", "{path}" } }"#,
    );
    let report = w.p("home/Documents/report.txt");
    w.ok(&["act", report.to_str().unwrap(), "edit"]);
    assert_eq!(
        w.ran("editor"),
        format!("--in-terminal\nnvim\n{}\n", report.display())
    );
    // With no terminal setting the rule is not offered.
    w.init(
        r#"manifold.action{ id = "edit", label = "Edit",
             applies_to = { domain = "files", type = "file" }, run = { "{terminal}", "nvim", "{path}" } }"#,
    );
    w.ok(&["reload"]);
    let err = w.failed(&["act", report.to_str().unwrap(), "edit"]);
    assert!(err.contains("no action 'edit'"), "{err}");
}

#[test]
fn settings_reach_the_plugins_they_belong_to() {
    let w = World::new();
    std::fs::create_dir_all(w.p("elsewhere/deep")).unwrap();
    std::fs::write(w.p("elsewhere/deep/needle.txt"), "").unwrap();
    std::fs::write(w.p("elsewhere/deep/needle.o"), "").unwrap();
    w.init(&format!(
        "manifold.settings{{ file_roots = {{ '{}' }}, ignore = {{ '*.o' }} }}",
        w.p("elsewhere").display()
    ));
    // Search the configured root, not home; the extra ignore hides *.o.
    let deadline = Instant::now() + Duration::from_secs(10);
    let found = loop {
        let v = w.json(&["search", "needle", "--json"]);
        if v["partial"] == false {
            break v;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        ids(&found),
        [w.p("elsewhere/deep/needle.txt").display().to_string()]
    );
    assert!(w.doctor().contains(&w.p("elsewhere").display().to_string()));
}

#[test]
fn reload_applies_changes_and_a_bad_edit_changes_nothing() {
    let w = World::new();
    w.init(PROJECT_FOLDER);
    assert!(ids(&w.json(&["list", "files", "--json"])).contains(&"proj:manifold".into()));
    assert!(w.doctor().contains("config"));

    // Edit, reload: the new item appears and the old one goes.
    w.init(&PROJECT_FOLDER.replace("proj:manifold", "proj:renamed"));
    assert_eq!(w.ok(&["reload"]), "reloaded\n");
    let now = ids(&w.json(&["list", "files", "--json"]));
    assert!(now.contains(&"proj:renamed".into()) && !now.contains(&"proj:manifold".into()));

    // Break it: reload fails, says why, and the daemon keeps working.
    w.init("manifold.item{ id = 'oops' }");
    let err = w.failed(&["reload"]);
    assert!(
        err.contains("reload failed") && err.contains("manifold.item"),
        "{err}"
    );
    assert!(ids(&w.json(&["list", "files", "--json"])).contains(&"proj:renamed".into()));
    let doctor = w.doctor();
    assert!(
        doctor.contains("reload") && doctor.contains("manifold.item"),
        "{doctor}"
    );
    let v = w.manifold(&["reload", "--json"]);
    assert!(!v.status.success());
    let v: Value = serde_json::from_slice(&v.stdout).unwrap();
    assert_eq!(v["ok"], false);

    // Fix it: the warning goes.
    w.init(PROJECT_FOLDER);
    w.ok(&["reload"]);
    assert!(!w.doctor().contains("still running what was loaded before"));
    assert!(ids(&w.json(&["list", "files", "--json"])).contains(&"proj:manifold".into()));
}

#[test]
fn a_broken_config_at_start_up_leaves_a_working_daemon_that_says_why() {
    let w = World::new();
    w.init("this is not lua (");
    // Everything still works, on the defaults.
    let list = w.json(&["list", "files", "--json"]);
    assert_eq!(list["items"].as_array().unwrap().len(), 3);
    let doctor = w.doctor();
    assert!(
        doctor.contains("reload") && doctor.contains("init.lua"),
        "{doctor}"
    );
}

#[test]
fn an_id_another_provider_already_uses_is_refused_naming_both() {
    let w = World::new();
    // The files provider knows this path, so a script may not claim it.
    let taken = w.p("home/zeta.txt");
    w.init(&format!(
        "manifold.item{{ id = '{0}', label = 'Mine', domain = 'files', type = 'file',
                        properties = {{ path = '{0}' }} }}",
        taken.display()
    ));
    let doctor = w.doctor();
    assert!(
        doctor.contains("'lua'") && doctor.contains("'filesystem'") && doctor.contains("zeta.txt"),
        "{doctor}"
    );
    // The daemon is on the defaults: the path is still just the file.
    let found = w.json(&["list", "files", "--json"]);
    assert!(
        found["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["label"] != "Mine")
    );

    // The same through reload, and twice in one script.
    w.init("");
    w.ok(&["reload"]);
    w.init(&format!("{PROJECT_FOLDER}{PROJECT_FOLDER}"));
    let err = w.failed(&["reload"]);
    assert!(
        err.contains("'proj:manifold'") && err.contains("twice"),
        "{err}"
    );
}

#[test]
fn doctor_says_where_the_config_came_from() {
    let w = World::new();
    let missing = w.doctor();
    assert!(missing.contains("init.lua (optional)"), "{missing}");
    w.init(&format!(
        "{PROJECT_FOLDER}\nmanifold.action{{ id = 'e', label = 'E', applies_to = {{ domain = 'files' }}, run = {{ 'editor' }} }}"
    ));
    w.ok(&["reload"]);
    let loaded = w.doctor();
    assert!(loaded.contains("1 item(s), 1 action rule(s)"), "{loaded}");
}

#[test]
fn weights_add_points_to_a_domain_and_doctor_says_so_and_an_unknown_domain_is_named() {
    let w = World::new();
    w.init("manifold.settings{ weights = { files = 30 } }");
    let found = w.json(&[
        "search",
        "report",
        "--order",
        "ranked",
        "--json",
        "--explain",
    ]);
    let parts = found["items"][0]["rank"]["parts"].as_array().unwrap();
    let weight = parts
        .iter()
        .find(|p| p["what"] == "domain weight")
        .expect("a domain weight part");
    assert_eq!(weight["points"], 30);
    let doctor = w.doctor();
    assert!(doctor.contains("files +30"), "{doctor}");

    // A domain nobody serves: the daemon keeps what it had and names it.
    w.init("manifold.settings{ weights = { nope = 5 } }");
    let out = w.manifold(&["reload"]);
    let said =
        String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("'nope'"), "{said}");
}
