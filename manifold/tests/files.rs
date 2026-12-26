//! The files slice through the real binary: a private home folder, a real
//! daemon, the real CLI, and a fake `xdg-open` that records what it is given.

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
        for d in ["run", "state", "data/applications", "bin", "nobin"] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        for f in [
            "home/Documents/report.txt",
            "home/Documents/notes/todo.md",
            "home/Projects/manifold/src/main.rs",
            "home/.config/hypr/hyprland.conf",
            "home/zeta.txt",
        ] {
            std::fs::create_dir_all(w.p(f).parent().unwrap()).unwrap();
            std::fs::write(w.p(f), "").unwrap();
        }
        let opener = w.p("bin/xdg-open");
        std::fs::write(
            &opener,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\n",
                w.p("opened").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// Run the CLI. `with_opener` picks whether the fake xdg-open is on PATH.
    fn run(&self, with_opener: bool, args: &[&str]) -> Output {
        let bin = if with_opener { "bin" } else { "nobin" };
        Command::new(env!("CARGO_BIN_EXE_manifold"))
            .args(args)
            .env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", self.p(bin))
            .output()
            .unwrap()
    }

    fn manifold(&self, args: &[&str]) -> Output {
        self.run(true, args)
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

    /// Search until the shared walk has finished, then return the result.
    fn search_when_complete(&self, text: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = self.json(&["search", text, "--json"]);
            if v["partial"] == false {
                return v;
            }
            assert!(Instant::now() < deadline, "the walk never finished");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_opened(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(self.p("opened"))
                && !text.is_empty()
            {
                return text;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the opener never ran");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Shut the daemon down, then kill whatever the test left running.
        common::reap(&self.p("run"));
    }
}

fn labels(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn list_files_shows_the_top_of_home_and_can_look_inside_a_folder() {
    let w = World::new();
    let top = w.json(&["list", "files", "--json"]);
    assert_eq!(labels(&top), ["Documents", "Projects", "zeta.txt"]);
    assert_eq!(top["items"][0]["domain"], "files");
    assert_eq!(top["items"][0]["type"], "folder");
    let actions: Vec<_> = top["items"][0]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    // A row carries the default action and says how many more there are.
    assert_eq!(actions, ["enter"]);
    assert_eq!(top["items"][0]["more_actions"], 1);

    let docs = w.p("home/Documents");
    let inside = w.json(&["list", "files", "--in", docs.to_str().unwrap(), "--json"]);
    assert_eq!(labels(&inside), ["notes", "report.txt"]);
    assert_eq!(inside["parent"], w.p("home").to_str().unwrap());

    let plain = String::from_utf8(w.manifold(&["list", "files"]).stdout).unwrap();
    assert!(
        plain.contains("Documents") && plain.contains("enter (+1)"),
        "{plain}"
    );
}

#[test]
fn a_row_carries_the_default_action_and_a_count_item_gives_the_rest_and_no_location_text() {
    let w = World::new();
    let file = w.p("home/Documents/report.txt");
    let file = file.to_str().unwrap();
    // A folder offers two actions: its row has one and says there is one more.
    let rows = w.search_when_complete("notes");
    let row = rows["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "folder")
        .unwrap();
    assert_eq!(row["actions"].as_array().unwrap().len(), 1);
    assert_eq!(row["actions"][0]["id"], "enter");
    assert_eq!(row["more_actions"], 1);
    assert!(row.get("subtitle").is_none(), "{row}");
    let whole = w.json(&["item", row["id"].as_str().unwrap(), "--json"]);
    let ids: Vec<&str> = whole["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["enter", "open"]);
    assert!(whole.get("more_actions").is_none(), "{whole}");
    // The human form of `item` says where the file is.
    let plain = String::from_utf8(w.manifold(&["item", file]).stdout).unwrap();
    assert!(plain.contains("in: ~/Documents"), "{plain}");
}

#[test]
fn a_file_is_described_with_what_the_disk_says_on_rows_and_in_item() {
    let w = World::new();
    let file = w.p("home/Documents/report.txt");
    std::fs::write(&file, "twelve bytes").unwrap();
    let id = file.to_str().unwrap();
    let want = |p: &Value| {
        assert_eq!(p["ext"], "txt");
        assert_eq!(p["size"], 12);
        assert!(p["mtime"].as_i64().unwrap() > 1_600_000_000, "{p}");
        assert_eq!(p["mode"].as_u64().unwrap() & 0o600, 0o600, "{p}");
        assert!(
            p.get("hidden").is_none() && p.get("symlink").is_none(),
            "{p}"
        );
    };
    want(&w.json(&["item", id, "--json"])["properties"]);
    let rows = w.search_when_complete("report");
    want(&rows["items"][0]["properties"]);
    let inside = w.json(&[
        "list",
        "files",
        "--in",
        w.p("home/Documents").to_str().unwrap(),
        "--json",
    ]);
    let row = inside["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["label"] == "report.txt")
        .unwrap();
    want(&row["properties"]);
    // A dotfile says so.
    let hidden = w.p("home/.config/hypr/hyprland.conf");
    let said = w.json(&["item", hidden.to_str().unwrap(), "--json"]);
    assert_eq!(said["properties"]["ext"], "conf");
    let dot = w.json(&["item", w.p("home/.config").to_str().unwrap(), "--json"]);
    assert_eq!(dot["properties"]["hidden"], true);
    assert!(dot["properties"].get("size").is_none(), "{dot}");
}

#[test]
fn a_file_is_typed_from_its_name_by_the_systems_mime_data_and_doctor_says_where_from() {
    let w = World::new();
    std::fs::create_dir_all(w.p("data/mime")).unwrap();
    std::fs::write(w.p("data/mime/globs2"), "50:text/markdown:*.md\n").unwrap();
    let md = w.p("home/Documents/notes/todo.md");
    let said = w.json(&["item", md.to_str().unwrap(), "--json"]);
    assert_eq!(said["properties"]["mime"], "text/markdown");
    assert_eq!(said["icon"], "text-markdown");
    // A name the data says nothing about has no type; a folder has an icon only.
    let txt = w.json(&["item", w.p("home/zeta.txt").to_str().unwrap(), "--json"]);
    assert!(txt["properties"].get("mime").is_none(), "{txt}");
    let folder = w.json(&["item", w.p("home/Documents").to_str().unwrap(), "--json"]);
    assert_eq!(folder["icon"], "folder");
    let doctor = String::from_utf8(w.manifold(&["doctor"]).stdout).unwrap();
    assert!(
        doctor.contains("file types: 1 name patterns from 1 directory"),
        "{doctor}"
    );
}

#[test]
fn a_file_lists_the_apps_that_open_it_from_the_cli_defaults_first() {
    let w = World::new();
    std::fs::create_dir_all(w.p("data/mime")).unwrap();
    std::fs::write(w.p("data/mime/globs2"), "50:text/markdown:*.md\n").unwrap();
    std::fs::write(w.p("data/mime/subclasses"), "text/markdown text/plain\n").unwrap();
    for (id, name, mimes) in [
        ("zed.desktop", "Zed", "text/markdown;"),
        ("pager.desktop", "Pager", "text/plain;"),
        ("image.desktop", "Image", "image/png;"),
    ] {
        std::fs::write(
            w.p("data/applications").join(id),
            format!(
                "[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\nMimeType={mimes}\n"
            ),
        )
        .unwrap();
    }
    std::fs::create_dir_all(w.p("home/.config")).unwrap();
    std::fs::write(
        w.p("home/.config/mimeapps.list"),
        "[Default Applications]\ntext/plain=pager.desktop;\n",
    )
    .unwrap();
    let md = w.p("home/Documents/notes/todo.md");
    let md = md.to_str().unwrap();

    let listed = w.json(&["related", md, "--json"]);
    let kinds: Vec<(&str, &str)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["name"].as_str().unwrap(), r["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(kinds, [("folder", "stored"), ("open-with", "queried")]);

    let apps = w.json(&["related", md, "open-with", "--json"]);
    let ids: Vec<&str> = apps["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    // The default (for plain text, a kind of markdown) first, then the app that says markdown.
    assert_eq!(ids, ["pager.desktop", "zed.desktop"]);
    assert_eq!(apps["items"][0]["domain"], "apps");
    // The long way round, and text narrows it.
    let long = w.json(&[
        "search",
        "--scope",
        md,
        "--relation",
        "open-with",
        "ze",
        "--json",
    ]);
    assert_eq!(long["items"][0]["id"], "zed.desktop");
    assert_eq!(long["items"].as_array().unwrap().len(), 1);
}

#[test]
fn item_detail_reads_what_the_name_cannot_say_and_a_plain_item_does_not() {
    let w = World::new();
    // A PNG header (3 x 2) under a name that says nothing, and a script.
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 0, 3, 0, 0, 0, 2, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let size = png.len();
    std::fs::write(w.p("home/Documents/mystery"), png).unwrap();
    std::fs::write(w.p("home/Documents/tool"), "#!/bin/sh\necho hi\n").unwrap();
    std::fs::set_permissions(
        w.p("home/Documents/tool"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let id = w.p("home/Documents/mystery");
    let id = id.to_str().unwrap();

    let plain = w.json(&["item", id, "--json"]);
    assert!(plain["properties"].get("content_type").is_none(), "{plain}");
    assert_eq!(plain["properties"]["size"], size);

    let detailed = w.json(&["item", id, "--detail", "--json"]);
    assert_eq!(detailed["properties"]["content_type"], "image/png");
    assert_eq!(detailed["properties"]["width"], 3);
    assert_eq!(detailed["properties"]["height"], 2);
    assert_eq!(
        detailed["properties"]["size"], size,
        "the listed tier is still there"
    );

    let tool = w.p("home/Documents/tool");
    let tool = w.json(&["item", tool.to_str().unwrap(), "--detail", "--json"]);
    assert_eq!(tool["properties"]["runs"], "script");

    // Rows never carry it, even for a file already read.
    let rows = w.json(&["search", "mystery", "--json"]);
    assert!(
        rows["items"][0]["properties"].get("content_type").is_none(),
        "{rows}"
    );
}

#[test]
fn an_app_lists_the_files_it_opens_from_the_cli() {
    let w = World::new();
    std::fs::create_dir_all(w.p("data/mime")).unwrap();
    std::fs::write(
        w.p("data/mime/globs2"),
        "50:text/markdown:*.md\n50:image/png:*.png\n",
    )
    .unwrap();
    std::fs::write(
        w.p("data/applications/md.desktop"),
        "[Desktop Entry]\nType=Application\nName=Mdview\nExec=mdview %f\nMimeType=text/markdown;\n",
    )
    .unwrap();
    std::fs::write(w.p("home/Documents/notes/pic.png"), "").unwrap();
    let listed = w.json(&["related", "md.desktop", "opens", "--json"]);
    let ids: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert!(ids[0].ends_with("/Documents/notes/todo.md"), "{ids:?}");
    let relations = w.json(&["related", "md.desktop", "--json"]);
    assert!(
        relations
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "opens" && r["kind"] == "queried"),
        "{relations}"
    );
}

#[test]
fn open_with_runs_the_chosen_app_on_the_file_and_refuses_what_the_relation_does_not_give() {
    let w = World::new();
    std::fs::create_dir_all(w.p("data/mime")).unwrap();
    std::fs::write(
        w.p("data/mime/globs2"),
        "50:text/markdown:*.md\n50:image/png:*.png\n",
    )
    .unwrap();
    for (id, name, exec, mimes) in [
        (
            "pathy.desktop",
            "Pathy",
            "pathy --flag %f",
            "text/markdown;",
        ),
        ("urly.desktop", "Urly", "urly %u", "text/markdown;"),
        ("images.desktop", "Images", "images %f", "image/png;"),
    ] {
        std::fs::write(
            w.p("data/applications").join(id),
            format!(
                "[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nMimeType={mimes}\n"
            ),
        )
        .unwrap();
    }
    for program in ["pathy", "urly", "images"] {
        let path = w.p("bin").join(program);
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\n{{ echo {program}; printf '%s\\n' \"$@\"; }} >> {}\n",
                w.p("ran").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let md = w.p("home/Documents/notes/todo.md");
    let md = md.to_str().unwrap();

    // The file offers it as an action on a pair.
    let item = w.json(&["item", md, "--json"]);
    let open_with = item["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "open-with")
        .unwrap();
    assert_eq!(open_with["with"], "open-with");

    // Without --with it says what it needs and how to see the choices.
    let bare = w.manifold(&["act", md, "open-with"]);
    assert!(!bare.status.success());
    let err = String::from_utf8_lossy(&bare.stderr);
    assert!(
        err.contains("needs a second item") && err.contains("manifold related"),
        "{err}"
    );

    // An app that does not open markdown is refused, and nothing runs.
    let wrong = w.manifold(&["act", md, "open-with", "--with", "images.desktop"]);
    assert!(!wrong.status.success());
    let err = String::from_utf8_lossy(&wrong.stderr);
    assert!(
        err.contains("is not one of what 'open-with' gives"),
        "{err}"
    );
    assert!(!w.p("ran").exists());

    // A chosen app gets the file as a path, or as a URL when its line says %u.
    let ok = w.manifold(&["act", md, "open-with", "--with", "pathy.desktop"]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok = w.manifold(&["act", md, "open-with", "--with", "urly.desktop"]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let ran = loop {
        let text = std::fs::read_to_string(w.p("ran")).unwrap_or_default();
        if text.contains("urly") || Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(ran.contains(&format!("pathy\n--flag\n{md}\n")), "{ran}");
    assert!(ran.contains(&format!("urly\nfile://{md}\n")), "{ran}");
}

#[test]
fn a_file_leads_to_its_folder_through_related_with_no_frontend() {
    let w = World::new();
    let file = w.p("home/Documents/notes/todo.md");
    let file = file.to_str().unwrap();
    let folder = w.p("home/Documents/notes");

    // The row carries the relation's name, not its target.
    let row = w.json(&["item", file, "--json"]);
    assert_eq!(row["relations"], serde_json::json!(["folder"]));
    assert!(row["properties"].get("parent").is_none(), "{row}");

    let listed = w.json(&["related", file, "--json"]);
    assert_eq!(
        listed,
        serde_json::json!([{"name": "folder", "label": "Folder", "kind": "stored"}])
    );
    let plain = String::from_utf8(w.manifold(&["related", file]).stdout).unwrap();
    assert!(
        plain.contains("folder") && plain.contains("stored"),
        "{plain}"
    );

    let followed = w.json(&["related", file, "folder", "--json"]);
    assert_eq!(followed["items"][0]["id"], folder.to_str().unwrap());
    assert_eq!(followed["items"][0]["type"], "folder");
    assert_eq!(followed["items"].as_array().unwrap().len(), 1);
    // The same request spelled the long way.
    let long = w.json(&["search", "--scope", file, "--relation", "folder", "--json"]);
    assert_eq!(long["items"], followed["items"]);

    // Follow it twice: up to the folder that holds the folder.
    let up = w.json(&["related", folder.to_str().unwrap(), "folder", "--json"]);
    assert_eq!(
        up["items"][0]["id"],
        w.p("home/Documents").to_str().unwrap()
    );

    let missing = w.manifold(&["related", file, "nope"]);
    assert!(!missing.status.success());
    let err = String::from_utf8_lossy(&missing.stderr);
    assert!(
        err.contains("no relation 'nope'") && err.contains("folder"),
        "{err}"
    );
    assert!(!w.manifold(&["related", "/no/such/thing"]).status.success());
}

#[test]
fn search_finds_files_in_the_background_walk_and_reports_partial_until_done() {
    let w = World::new();
    let v = w.search_when_complete("hyprland");
    assert_eq!(labels(&v), ["hyprland.conf"]);
    let v = w.search_when_complete("src/main");
    assert_eq!(labels(&v), ["main.rs"]);
    // Apps and files are searched together; there are no apps here.
    assert!(
        w.search_when_complete("zzzzqq")["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn acting_on_a_file_opens_it_and_on_a_folder_enters_it() {
    let w = World::new();
    let file = w.p("home/zeta.txt");
    let out = w.manifold(&["act", file.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(w.wait_for_opened(), format!("{}\n", file.display()));

    // A folder's default action is `enter`: it prints where to browse.
    let folder = w.p("home/Projects");
    let out = w.manifold(&["act", folder.to_str().unwrap()]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("browse: {}\n", folder.display())
    );
    let v = w.json(&["act", folder.to_str().unwrap(), "--json"]);
    assert_eq!(v["ok"], true);
    assert_eq!(v["browse"], folder.to_str().unwrap());

    // `open` on a folder hands it to the opener instead.
    let before = w.wait_for_opened().lines().count();
    let out = w.manifold(&["act", folder.to_str().unwrap(), "open"]);
    assert!(out.status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.wait_for_opened().lines().count() == before {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        w.wait_for_opened()
            .ends_with(&format!("{}\n", folder.display()))
    );
}

#[test]
fn without_an_opener_files_have_no_open_action_and_doctor_says_so() {
    let w = World::new();
    let file = w.p("home/zeta.txt");
    let out = w.run(false, &["act", file.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no actions available"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listed = String::from_utf8(w.run(false, &["list", "files"]).stdout).unwrap();
    assert!(
        listed.contains("Documents"),
        "everything else still works: {listed}"
    );
    let doctor = String::from_utf8(w.run(false, &["doctor"]).stdout).unwrap();
    assert!(doctor.contains("missing  file opener"), "{doctor}");
    assert!(doctor.contains("no 'open' action"), "{doctor}");
}

#[test]
fn doctor_describes_the_file_index() {
    let w = World::new();
    w.search_when_complete("zeta");
    let doctor = String::from_utf8(w.manifold(&["doctor"]).stdout).unwrap();
    assert!(doctor.contains("file index"), "{doctor}");
    assert!(doctor.contains("entries, walked in"), "{doctor}");
    assert!(doctor.contains("file opener"), "{doctor}");
}
