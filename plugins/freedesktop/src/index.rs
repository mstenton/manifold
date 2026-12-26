//! Finding apps: scan the desktop entry directories and keep the ones that
//! should be shown.
//!
//! Directories are searched in priority order (`$XDG_DATA_HOME` first, then
//! `$XDG_DATA_DIRS`). A desktop id seen in an earlier directory shadows the
//! same id in a later one, *including* when the earlier entry is hidden:
//! that is how a user hides a system app.

use crate::desktop_entry::{self, DesktopFile};
use crate::env::Env;
use crate::exec;
use manifold_core::Item;
use manifold_domains::apps::{App, ExtraAction};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct Indexed {
    pub item: Item,
    /// Texts the fuzzy matcher tries (localised name, generic name, English name).
    pub names: Vec<String>,
    /// The types the entry says it opens (`MimeType=`), as written.
    pub mimes: Vec<String>,
    /// Where a file goes in the command, for "open with".
    pub template: exec::Template,
}

#[derive(Default)]
pub struct Index {
    pub apps: Vec<Indexed>,
    /// How many entries need a terminal (for `doctor`).
    pub terminal_apps: usize,
    /// Directories that exist and were read.
    pub scanned: Vec<PathBuf>,
}

pub fn scan(env: &Env) -> Index {
    let mut index = Index::default();
    let mut seen: HashSet<String> = HashSet::new();
    for dir in env.application_dirs() {
        if !dir.is_dir() {
            continue;
        }
        index.scanned.push(dir.clone());
        let mut files = Vec::new();
        collect(&dir, &dir, 0, &mut files);
        files.sort();
        for (id, path) in files {
            if !seen.insert(id.clone()) {
                continue; // shadowed by an earlier directory
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let file = desktop_entry::parse(&text);
            let Some((app, template)) = build_app(&id, &path, &file, env) else {
                continue;
            };
            let mimes = file.entry.list("MimeType");
            let mut names = vec![app.name.clone()];
            if let Some(d) = &app.subtitle {
                names.push(d.clone());
            }
            index.terminal_apps += usize::from(app.terminal);
            index.apps.push(Indexed {
                names,
                mimes,
                template,
                item: app.into_item(),
            });
        }
    }
    index
}

/// `.desktop` files under `dir`, with their desktop id: the path relative to
/// the directory with `/` replaced by `-`.
fn collect(root: &Path, dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, depth + 1, out);
        } else if path.extension().is_some_and(|e| e == "desktop")
            && let Ok(rel) = path.strip_prefix(root)
        {
            let id = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("-");
            out.push((id, path));
        }
    }
}

/// Apply the visibility rules and build the app, or `None` if it should not
/// be shown (not an application, `Hidden`, `NoDisplay`, wrong desktop,
/// `TryExec` missing, no usable `Exec`).
pub fn build_app(
    id: &str,
    path: &Path,
    file: &DesktopFile,
    env: &Env,
) -> Option<(App, exec::Template)> {
    let e = &file.entry;
    if e.get("Type") != Some("Application") || e.bool("Hidden") || e.bool("NoDisplay") {
        return None;
    }
    let desktops = env.desktops();
    let only = e.list("OnlyShowIn");
    if !only.is_empty() && !only.iter().any(|d| desktops.contains(d)) {
        return None;
    }
    if e.list("NotShowIn").iter().any(|d| desktops.contains(d)) {
        return None;
    }
    if let Some(try_exec) = e.get("TryExec")
        && env.which(try_exec).is_none()
    {
        return None;
    }

    let locales = env.locales();
    let name = e.localized("Name", &locales)?.to_string();
    let path = path.to_str();
    fn fixed<'a>(
        e: &'a desktop_entry::Group,
        name: &'a str,
        path: Option<&'a str>,
    ) -> exec::Fixed<'a> {
        exec::Fixed {
            name,
            icon: e.get("Icon"),
            desktop_file: path,
        }
    }
    // `launch` has no file: the slots go. "Open with" expands the same
    // template with a file, from the index (the item does not carry it).
    let template = exec::parse(e.get("Exec")?, &fixed(e, &name, path))?;
    let argv = template.expand(&[]);

    let extra_actions = e
        .list("Actions")
        .into_iter()
        .filter_map(|action_id| {
            let group = file.actions.get(&action_id)?;
            Some(ExtraAction {
                label: group.localized("Name", &locales)?.to_string(),
                argv: exec::parse(group.get("Exec")?, &fixed(e, &name, path))?.expand(&[]),
                id: action_id,
            })
        })
        .collect();

    let app = App {
        id: id.to_string(),
        name,
        subtitle: e
            .localized("Comment", &locales)
            .or_else(|| e.localized("GenericName", &locales))
            .map(String::from),
        icon: e.get("Icon").map(String::from),
        argv,
        terminal: e.bool("Terminal"),
        extra_actions,
    };
    Some((app, template))
}
