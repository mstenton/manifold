//! Command-line behaviour that isn't about one domain.

use manifold_core::Client;
use std::path::PathBuf;
use std::process::{Command, Output};

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["run", "state", "data/applications", "bin", "config", "home"] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn env<'a>(&self, c: &'a mut Command) -> &'a mut Command {
        c.env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", self.p("bin"))
            .env_remove("ROFI_PLUGIN_PATH")
    }

    fn manifold(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_manifold"));
        c.args(args);
        self.env(&mut c).output().unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Ok(mut c) = Client::connect(&self.p("run/manifold/manifold.sock"))
            && c.hello("test", 0).is_ok()
        {
            let _ = c.shutdown();
        }
    }
}

#[test]
fn a_closed_pipe_ends_the_command_quietly_instead_of_panicking() {
    let w = World::new();
    // More output than a pipe holds, so the write after `head` exits fails.
    for n in 0..4000 {
        std::fs::write(
            w.p(&format!("home/a-fairly-long-file-name-number-{n:05}.txt")),
            "",
        )
        .unwrap();
    }
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(format!(
        "{} list files | head -1",
        env!("CARGO_BIN_EXE_manifold")
    ));
    // `head` has to be found; there is still no rofi in /usr/bin that matters here.
    let out = w.env(&mut c).env("PATH", "/usr/bin:/bin").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).lines().count() == 1);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "{stderr}"
    );
    // And the daemon survived the client hanging up.
    assert!(w.manifold(&["status"]).status.success());
}

#[test]
fn doctor_says_what_the_rofi_frontend_needs() {
    let w = World::new();
    // The private PATH has no rofi. Whether the plugin is found depends on
    // the machine running the test (unit tests cover both outcomes), so only
    // its presence in the output is checked.
    let out = String::from_utf8(w.manifold(&["doctor"]).stdout).unwrap();
    assert!(out.contains("missing  rofi: not found on PATH"), "{out}");
    assert!(out.contains("rofi-blocks: "), "{out}");
    assert!(out.contains("the command line still works"), "{out}");
    // The same lines are in --json, so scripts see them too.
    let json = String::from_utf8(w.manifold(&["doctor", "--json"]).stdout).unwrap();
    assert!(json.contains("\"name\":\"rofi-blocks\""), "{json}");
}
