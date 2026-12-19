//! Relationships: mime -> apps, app -> files, app -> command, process -> app.
//! Own mime table from shared-mime-info's globs2 (a ~40-line reader), because the
//! crates were 21-55 us per name; aliases and subclasses from the same directory.
use crate::util::*;
use std::collections::{HashMap, HashSet};

pub struct Globs { ext: HashMap<String, String>, literal: HashMap<String, String>, other: usize }
impl Globs {
    pub fn load() -> Globs {
        let t = std::fs::read_to_string("/usr/share/mime/globs2").unwrap();
        let (mut ext, mut literal, mut other) = (HashMap::new(), HashMap::new(), 0);
        let mut best: HashMap<String, i32> = HashMap::new();
        for l in t.lines() { if l.starts_with('#') { continue } let p: Vec<&str> = l.split(':').collect(); if p.len() < 3 { continue }
            let w: i32 = p[0].parse().unwrap_or(50); let (mime, glob) = (p[1], p[2]);
            let cs = p.get(3).is_some_and(|f| f.contains("cs"));
            if let Some(e) = glob.strip_prefix("*.") { if !e.contains(['*', '?', '[']) { let k = if cs { e.to_string() } else { e.to_lowercase() };
                if best.get(&k).is_none_or(|b| w > *b) { best.insert(k.clone(), w); ext.insert(k, mime.to_string()); } continue } }
            if !glob.contains(['*', '?', '[']) { literal.insert(glob.to_string(), mime.to_string()); continue }
            other += 1; }
        Globs { ext, literal, other }
    }
    pub fn guess(&self, name: &str) -> Option<&str> {
        if let Some(m) = self.literal.get(name) { return Some(m) }
        let lower = name.to_lowercase();
        let mut rest = lower.as_str();
        while let Some(i) = rest.find('.') { rest = &rest[i + 1..]; if let Some(m) = self.ext.get(rest) { return Some(m) } }
        None
    }
}

pub fn run(a: &[String]) {
    let files = read_list(&a[0]);
    let n = files.len();
    println!("== relationships over {} ({n} files)", a[0].rsplit('/').next().unwrap());
    let (g, t) = timed(Globs::load);
    println!("globs2 table: loaded in {:.2} ms, {} extensions, {} literal names, {} complex patterns ignored", t.as_secs_f64() * 1e3, g.ext.len(), g.literal.len(), g.other);
    bench("own globs2 lookup by file name", n, 10, || files.iter().filter(|f| g.guess(f.rsplit('/').next().unwrap()).is_some()).count() as u64);
    let named = files.iter().filter(|f| g.guess(f.rsplit('/').next().unwrap()).is_some()).count();
    println!("   {named}/{n} files get a mime from their name");
    // aliases & subclasses
    let alias: HashMap<String, String> = std::fs::read_to_string("/usr/share/mime/aliases").unwrap().lines().filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string()))).collect();
    let sub: HashMap<String, Vec<String>> = { let mut m: HashMap<String, Vec<String>> = HashMap::new(); for l in std::fs::read_to_string("/usr/share/mime/subclasses").unwrap().lines() { if let Some((c, p)) = l.split_once(' ') { m.entry(c.to_string()).or_default().push(p.to_string()); } } m };
    println!("   {} aliases, {} subclass entries", alias.len(), sub.len());
    // apps: desktop file -> MimeType, via mimeinfo.cache (the system's own reverse index) + user mimeapps defaults
    let mut by_mime: HashMap<String, Vec<String>> = HashMap::new();
    for d in ["/usr/share/applications", &format!("{}/.local/share/applications", std::env::var("HOME").unwrap())] {
        if let Ok(t) = std::fs::read_to_string(format!("{d}/mimeinfo.cache")) { for l in t.lines() { if let Some((m, a)) = l.split_once('=') { by_mime.entry(m.into()).or_default().extend(a.split(';').filter(|s| !s.is_empty()).map(String::from)); } } } }
    let handlers = |m: &str, with_sub: bool| -> usize {
        let m = alias.get(m).map(String::as_str).unwrap_or(m);
        let mut set: HashSet<&str> = HashSet::new();
        let mut stack = vec![m]; let mut seen = HashSet::new();
        while let Some(x) = stack.pop() { if !seen.insert(x) { continue }
            if let Some(v) = by_mime.get(x) { set.extend(v.iter().map(String::as_str)); }
            if with_sub { if let Some(ps) = sub.get(x) { stack.extend(ps.iter().map(String::as_str)); } if x.starts_with("text/") && x != "text/plain" { stack.push("text/plain"); } } }
        set.len() };
    // per-file: exact handlers vs inherited
    let mut exact = 0usize; let mut inh = 0usize; let mut tot_named = 0usize;
    for f in &files { if let Some(m) = g.guess(f.rsplit('/').next().unwrap()) { tot_named += 1; if handlers(m, false) > 0 { exact += 1 } if handlers(m, true) > 0 { inh += 1 } } }
    println!("   files (with a name-mime) having >=1 app: exact mime {exact}/{tot_named}, with alias+subclass walk {inh}/{tot_named}");
    bench("file -> apps (name -> mime -> handlers incl. subclass walk)", n, 5, || files.iter().map(|f| g.guess(f.rsplit('/').next().unwrap()).map(|m| handlers(m, true)).unwrap_or(0) as u64).sum());
    bench("file -> apps (exact mime only)", n, 5, || files.iter().map(|f| g.guess(f.rsplit('/').next().unwrap()).map(|m| handlers(m, false)).unwrap_or(0) as u64).sum());
    // reverse: app -> files = need the mime of each file once (index), then group
    let (counts, t) = timed(|| { let mut c: HashMap<&str, usize> = HashMap::new(); for f in &files { if let Some(m) = g.guess(f.rsplit('/').next().unwrap()) { *c.entry(m).or_default() += 1; } } c });
    println!("   reverse index build (mime -> file count) over {n} files: {:.2} ms, {} distinct mimes", t.as_secs_f64() * 1e3, counts.len());
    // app -> number of files it can open
    let mut apps: HashMap<&str, usize> = HashMap::new();
    for (m, c) in &counts { for a in by_mime.get(*m).into_iter().flatten() { *apps.entry(a.as_str()).or_default() += c; } }
    let mut top: Vec<_> = apps.iter().collect(); top.sort_by(|a, b| b.1.cmp(a.1));
    println!("   apps that can open at least one file here (exact): {}; top by file count: {:?}", apps.len(), top.iter().take(4).map(|(a, c)| format!("{a}:{c}")).collect::<Vec<_>>());
    bench("app -> files: sum over its mimes using the count index", 1, 50, || { let mut s = 0u64; for (m, a) in &by_mime { if a.iter().any(|x| x == "mpv.desktop") { s += counts.get(m.as_str()).copied().unwrap_or(0) as u64 } } s });
    bench("app -> files: scan all files, no index (name->mime->check)", n, 5, || { let mp: HashSet<&str> = by_mime.iter().filter(|(_, a)| a.iter().any(|x| x == "mpv.desktop")).map(|(m, _)| m.as_str()).collect(); files.iter().filter(|f| g.guess(f.rsplit('/').next().unwrap()).is_some_and(|m| mp.contains(m))).count() as u64 });
    // ext -> files (same extension, "more like this")
    bench("file -> same-extension files: build ext index", n, 5, || { let mut m: HashMap<&str, Vec<u32>> = HashMap::new(); for (i, f) in files.iter().enumerate() { if let Some((_, e)) = f.rsplit_once('.') { m.entry(e).or_default().push(i as u32); } } m.len() as u64 });
    // parent folder -> siblings
    bench("file -> siblings: group by parent", n, 5, || { let mut m: HashMap<&str, u32> = HashMap::new(); for f in &files { *m.entry(f.rsplit_once('/').unwrap().0).or_default() += 1; } m.len() as u64 });
}
