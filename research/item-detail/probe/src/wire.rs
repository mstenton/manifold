//! The cost of a richer item through Manifold's own path: build, adapters,
//! serialise (what the server does per snapshot), socket, parse, clone, compare.
use crate::util::*;
use manifold_core::protocol::{Response, WireRank};
use manifold_core::{Adapter, Item};
use manifold_domains::files::{self, FilesAdapter};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

#[derive(Clone, Copy, PartialEq)]
enum Level { Thin, Listed, Fat }

fn build(paths: &[String], level: Level, db: &xdg_mime::SharedMimeInfo, home: &str) -> Vec<Item> {
    paths.iter().map(|p| {
        let path = Path::new(p);
        let parent = path.parent().and_then(Path::to_str);
        let label = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let detail = parent.map(|d| d.strip_prefix(home).map(|r| format!("~{r}")).unwrap_or(d.to_string()));
        let mut item = files::item(p, p, parent, label, detail, false);
        if level != Level::Thin {
            let m = std::fs::symlink_metadata(p).ok();
            let mime = mime_guess::from_path(p).first_raw().unwrap_or("application/octet-stream");
            if let Some(m) = &m { item.properties.insert("size".into(), json!(m.size())); item.properties.insert("mtime".into(), json!(m.mtime())); }
            item.properties.insert("mime".into(), json!(mime));
            item.icon = Some(mime.replace('/', "-"));
            if level == Level::Fat {
                if let Some(m) = &m {
                    item.properties.insert("mode".into(), json!(m.mode() & 0o7777));
                    item.properties.insert("uid".into(), json!(m.uid()));
                    item.properties.insert("nlink".into(), json!(m.nlink()));
                    item.properties.insert("ctime".into(), json!(m.ctime()));
                    item.properties.insert("symlink".into(), json!(m.file_type().is_symlink()));
                }
                item.properties.insert("hidden".into(), json!(label.starts_with('.')));
                item.properties.insert("extension".into(), json!(label.rsplit_once('.').map(|x| x.1).unwrap_or("")));
                let xm = db.guess_mime_type().path(path).guess().mime_type().to_string();
                item.properties.insert("mime_content".into(), json!(xm));
                item.properties.insert("opened_by".into(), json!(["org.neovim.nvim.desktop", "emacs.desktop", "mpv.desktop"]));
                if let Ok(t) = lofty::read_from_path(path) {
                    use lofty::prelude::*;
                    if let Some(tag) = t.primary_tag() {
                        item.properties.insert("title".into(), json!(tag.title().map(|s| s.to_string())));
                        item.properties.insert("artist".into(), json!(tag.artist().map(|s| s.to_string())));
                        item.properties.insert("album".into(), json!(tag.album().map(|s| s.to_string())));
                    }
                    item.properties.insert("duration_ms".into(), json!(t.properties().duration().as_millis() as u64));
                } else if let Ok(s) = imagesize::size(path) {
                    item.properties.insert("width".into(), json!(s.width)); item.properties.insert("height".into(), json!(s.height));
                }
            }
        }
        item.actions = FilesAdapter.actions(&item);
        item
    }).collect()
}

fn results(items: Vec<Item>) -> Response {
    let ranks = (0..items.len()).map(|i| WireRank { group: 0, class: 3, score: 1000 - i as i32, parts: vec![] }).collect();
    Response::Results { generation: 7, items: Some(items), ranks, partial: false, done: true, parent: None, scope: None }
}

pub fn run(a: &[String]) {
    let paths = read_list(&a[0]);
    let n: usize = a[1].parse().unwrap();
    let paths: Vec<String> = paths.into_iter().take(n).collect();
    let n = paths.len();
    let home = std::env::var("HOME").unwrap();
    let db = xdg_mime::SharedMimeInfo::new();
    println!("== wire: {n} items from {}", a[0].rsplit('/').next().unwrap());
    let reps = if n > 5000 { 5 } else { 30 };
    for (name, level) in [("thin (today)", Level::Thin), ("listed (+size,mtime,mime,icon)", Level::Listed), ("fat (+mode,uid,nlink,tags,dims,apps...)", Level::Fat)] {
        println!("-- {name}");
        bench("build items (incl. stat/mime/tags I/O)", n, reps, || build(&paths, level, &db, &home).len() as u64);
        let before = crate::LIVE.load(std::sync::atomic::Ordering::Relaxed);
        let items = build(&paths, level, &db, &home);
        let after = crate::LIVE.load(std::sync::atomic::Ordering::Relaxed);
        println!("   heap held by {n} built Items (incl. paths, actions): {} KiB = {} B/item", (after - before) / 1024, (after - before) / n);
        let props = items.iter().map(|i| i.properties.len()).sum::<usize>() as f64 / n as f64;
        // serialise exactly as server.rs does
        let resp = results(items.clone());
        let bytes = serde_json::to_vec(&resp).unwrap().len() + 1;
        println!("   avg properties/item {props:.1}; one Results message = {} bytes ({:.0} B/item)", bytes, bytes as f64 / n as f64);
        bench("serde_json::to_vec(Results)", n, reps, || serde_json::to_vec(&resp).unwrap().len() as u64);
        let line = { let mut l = serde_json::to_vec(&resp).unwrap(); l.push(b'\n'); l };
        bench("client: serde_json::from_slice::<Response>", n, reps, || match serde_json::from_slice::<Response>(&line[..line.len() - 1]).unwrap() { Response::Results { items, .. } => items.unwrap().len() as u64, _ => 0 });
        bench("Vec<Item>::clone", n, reps, || items.clone().len() as u64);
        let other = items.clone();
        bench("Item::same_value over list (engine's change check)", n, reps, || items.iter().zip(&other).filter(|(a, b)| a.same_value(b)).count() as u64);
        // through a real unix socket, writer thread + reader
        bench("unix socket write+read of the line (1 message)", n, reps, || {
            let (mut a, mut b) = UnixStream::pair().unwrap();
            let l = line.clone();
            let h = std::thread::spawn(move || { a.write_all(&l).unwrap(); });
            let mut buf = Vec::with_capacity(l_len(&line)); b.read_to_end(&mut buf).unwrap(); h.join().unwrap(); buf.len() as u64
        });
        // the whole round: serialise + socket + parse
        bench("round: to_vec + socket + from_slice", n, reps, || {
            let l = { let mut l = serde_json::to_vec(&resp).unwrap(); l.push(b'\n'); l };
            let (mut a, mut b) = UnixStream::pair().unwrap();
            let h = std::thread::spawn(move || { a.write_all(&l).unwrap(); });
            let mut buf = Vec::new(); b.read_to_end(&mut buf).unwrap(); h.join().unwrap();
            match serde_json::from_slice::<Response>(&buf[..buf.len() - 1]).unwrap() { Response::Results { items, .. } => items.unwrap().len() as u64, _ => 0 }
        });
        if level == Level::Thin {
            let mut bare = items.clone(); for i in &mut bare { i.actions.clear(); }
            let nb = serde_json::to_vec(&results(bare)).unwrap().len();
            let mut noranks = items.clone(); for i in &mut noranks { i.properties.clear(); i.detail = None; }
            let nr = serde_json::to_vec(&results(noranks)).unwrap().len();
            println!("   of {} bytes: actions {} B ({:.0}/item), props+detail {} B ({:.0}/item); id,domain,type,label,ranks the rest", bytes, bytes - nb, (bytes - nb) as f64 / n as f64, bytes - nr - 0, (bytes - nr) as f64 / n as f64);
            println!("   sample: {}", serde_json::to_string(&items[items.len() / 2]).unwrap().chars().take(0).collect::<String>());
        }
        // in-memory size of one Item (properties map)
        let _: Value = json!(null);
    }
}
fn l_len(l: &[u8]) -> usize { l.len() }
