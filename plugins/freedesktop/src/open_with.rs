//! Opening a file with a chosen app: the integrator for the `open-with`
//! action, an action on a pair (the file and an app from the file's
//! `open-with` relation; the core has checked the app is one of them).
//!
//! The app's `Exec` line comes from this plugin's own index, by the app's id
//! (the app item does not carry it), with the file where the line puts it:
//! as a path or as a `file://` URL, one file, in the app's terminal when it
//! needs one.

use crate::desktop::Desktop;
use crate::env::Env;
use crate::process::spawn_detached;
use crate::terminal::{self, Terminal};
use manifold_core::{Action, Context, Integrator, Item, Outcome};
use manifold_domains::files;
use std::path::PathBuf;
use std::sync::Arc;

pub struct OpenWith {
    desktop: Arc<Desktop>,
    env: Env,
    terminal: Option<Terminal>,
    cwd: Option<PathBuf>,
}

impl OpenWith {
    pub fn new(desktop: Arc<Desktop>, env: Env, configured_terminal: Option<&str>) -> Self {
        OpenWith {
            desktop,
            terminal: terminal::choose(configured_terminal, &env).terminal,
            cwd: env.home.clone(),
            env,
        }
    }
}

impl Integrator for OpenWith {
    fn name(&self) -> &str {
        "open-with"
    }

    fn can_run(&self, item: &Item, action: &Action) -> bool {
        action.id == files::ACTION_OPEN_WITH && files::path_of(item).is_some()
    }

    fn run(&self, _: &Item, action: &Action, _: &Context) -> Result<Outcome, String> {
        Err(format!(
            "'{}' needs an app to open the file with",
            action.id
        ))
    }

    fn run_with(
        &self,
        item: &Item,
        _: &Action,
        with: &Item,
        context: &Context,
    ) -> Result<Outcome, String> {
        let path = files::path_of(item).ok_or("this item has no path")?;
        let state = self.desktop.state();
        let app = state
            .by_id
            .get(&with.id)
            .map(|&n| &state.index.apps[n])
            .ok_or_else(|| format!("'{}' is not a desktop entry known here", with.id))?;
        let slot = app
            .template
            .slot()
            .ok_or_else(|| format!("{} takes no file", with.label))?;
        let file = if slot.url {
            file_url(path)
        } else {
            path.to_string()
        };
        let argv = app.template.expand(&[&file]);
        let terminal = with
            .properties
            .get(manifold_domains::apps::prop::TERMINAL)
            .and_then(|t| t.as_bool())
            .unwrap_or(false);
        let argv = if terminal {
            self.terminal
                .as_ref()
                .ok_or("this app needs a terminal and none was found")?
                .wrap(&argv)
        } else {
            argv
        };
        spawn_detached(&self.env, &argv, self.cwd.as_deref(), context)?;
        Ok(Outcome::Done)
    }
}

/// `file:///a/b%20c`: a path as a URL (everything but the unreserved
/// characters and `/` is percent-encoded, byte by byte).
fn file_url(path: &str) -> String {
    let mut url = String::from("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                url.push(byte as char)
            }
            other => url.push_str(&format!("%{other:02X}")),
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::file_url;

    #[test]
    fn a_path_becomes_a_file_url_with_spaces_and_non_ascii_encoded() {
        assert_eq!(file_url("/a/b c/é.txt"), "file:///a/b%20c/%C3%A9.txt");
        assert_eq!(file_url("/plain-name_1.~x"), "file:///plain-name_1.~x");
    }
}
