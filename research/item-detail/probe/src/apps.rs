//! Desktop entries, icons, mime associations, PATH, running processes.
use crate::util::*;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

#[path = "../../../../plugins/freedesktop/src/desktop_entry.rs"]
#[allow(dead_code)]
mod desktop_entry;

fn app_dirs() -> Vec<PathBuf> {
    let home = std::env::var("HOME").unwrap();
    let mut v = vec![PathBuf::from(format!("{home}/.local/share/applications"))];
    let dd = std::env::var("XDG_DATA_DIRS").unwrap_or("/usr/local/share:/usr/share".into());
    for d in dd.split(':') { v.push(Path::new(d).join("applications")); }
    v.push(PathBuf::from(format!("{home}/.local/share/flatpak/exports/share/applications")));
    v.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    v.retain(|p| p.is_dir());
    v
}

fn desktop_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in app_dirs() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() { let p = e.path(); if p.extension().is_some_and(|x| x == "desktop") { out.push(p); } }
        }
    }
    out
}

pub fn run(_a: &[String]) {
    let files = desktop_files();
    let n = files.len();
    println!("== apps: {n} desktop files in {:?}", app_dirs());
    let locales = vec!["en_GB".to_string(), "en".to_string()];

    // key presence over the actual entries
    let mut keys: HashMap<String, usize> = HashMap::new();
    let mut texts = Vec::new();
    for f in &files { let t = std::fs::read_to_string(f).unwrap_or_default();
        let mut seen = BTreeSet::new();
        let mut in_entry = false;
        for l in t.lines() { let l = l.trim(); if l.starts_with('[') { in_entry = l == "[Desktop Entry]"; continue }
            if in_entry { if let Some((k, _)) = l.split_once('=') { seen.insert(k.split('[').next().unwrap().to_string()); } } }
        for k in seen { *keys.entry(k).or_default() += 1; }
        texts.push(t); }
    let mut kv: Vec<_> = keys.into_iter().collect(); kv.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    println!("   key -> entries having it (of {n}): {}", kv.iter().map(|(k, c)| format!("{k}:{c}")).collect::<Vec<_>>().join(" "));
    let bytes: usize = texts.iter().map(|t| t.len()).sum();
    println!("   total file bytes {bytes} (avg {})", bytes / n.max(1));

    bench("read_dir over application dirs", n, 20, || desktop_files().len() as u64);
    bench("read file only", n, 20, || files.iter().map(|f| std::fs::read_to_string(f).map(|t| t.len() as u64).unwrap_or(0)).sum());
    bench("Manifold's parser (parse text only)", n, 50, || texts.iter().map(|t| desktop_entry::parse(t).entry.get("Name").map(|s| s.len() as u64).unwrap_or(0)).sum());
    bench("Manifold's parser: read+parse+Name,Exec,Icon,MimeType,Keywords", n, 20, || {
        let mut s = 0u64;
        for f in &files { let t = std::fs::read_to_string(f).unwrap_or_default(); let d = desktop_entry::parse(&t);
            s += d.entry.localized("Name", &locales).map(|x| x.len()).unwrap_or(0) as u64
              + d.entry.get("Exec").map(|x| x.len()).unwrap_or(0) as u64
              + d.entry.get("Icon").map(|x| x.len()).unwrap_or(0) as u64
              + d.entry.list("MimeType").len() as u64 + d.entry.list("Keywords").len() as u64; }
        s });
    bench("freedesktop-desktop-entry from_path (all fields parsed)", n, 20, || {
        let mut s = 0u64;
        for f in &files { if let Ok(e) = freedesktop_desktop_entry::DesktopEntry::from_path(f.clone(), Some(&locales)) {
            s += e.name(&locales).map(|x| x.len()).unwrap_or(0) as u64 + e.exec().map(|x| x.len()).unwrap_or(0) as u64
              + e.mime_type().map(|v| v.len()).unwrap_or(0) as u64 + e.keywords(&locales).map(|v| v.len()).unwrap_or(0) as u64; } }
        s });
    // all apps in memory (what a cache would hold)
    let (parsed, _) = timed(|| texts.iter().map(|t| desktop_entry::parse(t)).collect::<Vec<_>>());
    let mimes_per_app: Vec<usize> = parsed.iter().map(|d| d.entry.list("MimeType").len()).collect();
    println!("   MimeType entries per app: max {} total {}", mimes_per_app.iter().max().unwrap(), mimes_per_app.iter().sum::<usize>());

    // ---- icons
    let names: Vec<String> = parsed.iter().filter_map(|d| d.entry.get("Icon").map(String::from)).collect();
    let abs = names.iter().filter(|n| n.starts_with('/')).count();
    println!("== icons: {} apps name an icon ({abs} by absolute path)", names.len());
    let theme = freedesktop_icons::default_theme_gtk();
    println!("   default theme (gtk settings): {theme:?}");
    let th = theme.unwrap_or("Adwaita".into());
    let look = |cache: bool, size: u16| -> u64 {
        let mut hit = 0u64;
        for nm in &names { if nm.starts_with('/') { hit += Path::new(nm).exists() as u64; continue }
            let mut b = freedesktop_icons::lookup(nm).with_size(size).with_theme(&th);
            if cache { b = b.with_cache(); }
            if b.find().is_some() { hit += 1 } }
        hit };
    let (h, t) = timed(|| look(false, 48));
    println!("   first lookup pass (theme {th}, 48px): {:.2} ms for {} names, {h} found", t.as_secs_f64() * 1e3, names.len());
    bench("freedesktop-icons lookup 48px, no cache", names.len(), 10, || look(false, 48));
    bench("freedesktop-icons lookup 48px, with_cache", names.len(), 10, || look(true, 48));
    // missing icon name (worst case: walks every theme dir)
    bench("freedesktop-icons lookup of a name that does not exist", 1, 20, || freedesktop_icons::lookup("no-such-icon-xyz").with_size(48).with_theme(&th).find().is_some() as u64);

    // ---- mime associations
    let home = std::env::var("HOME").unwrap();
    let mut by_mime: HashMap<String, Vec<String>> = HashMap::new(); // mime -> desktop ids
    let (_, t) = timed(|| {
        for (f, d) in files.iter().zip(&parsed) { let id = f.file_name().unwrap().to_string_lossy().to_string();
            for m in d.entry.list("MimeType") { by_mime.entry(m).or_default().push(id.clone()); } } });
    println!("== mime: built mime->apps from MimeType= in {:.3} ms ({} mimes, {} pairs)", t.as_secs_f64() * 1e3, by_mime.len(), by_mime.values().map(Vec::len).sum::<usize>());
    // mimeinfo.cache and mimeapps.list
    let mut cache_map: HashMap<String, Vec<String>> = HashMap::new();
    let (_, t) = timed(|| {
        for d in app_dirs() { if let Ok(t) = std::fs::read_to_string(d.join("mimeinfo.cache")) {
            for l in t.lines() { if let Some((m, a)) = l.split_once('=') { cache_map.entry(m.into()).or_default().extend(a.split(';').filter(|s| !s.is_empty()).map(String::from)); } } } } });
    println!("   mimeinfo.cache files parsed in {:.3} ms ({} mimes)", t.as_secs_f64() * 1e3, cache_map.len());
    let mut defaults: HashMap<String, Vec<String>> = HashMap::new();
    let (_, t) = timed(|| {
        let t = std::fs::read_to_string(format!("{home}/.config/mimeapps.list")).unwrap_or_default();
        let mut sec = String::new();
        for l in t.lines() { let l = l.trim(); if l.starts_with('[') { sec = l.into(); continue }
            if sec == "[Default Applications]" { if let Some((m, a)) = l.split_once('=') { defaults.insert(m.into(), a.split(';').filter(|s| !s.is_empty()).map(String::from).collect()); } } } });
    println!("   mimeapps.list [Default Applications] parsed in {:.3} ms ({} defaults)", t.as_secs_f64() * 1e3, defaults.len());
    bench("mime -> apps lookup (HashMap, per call)", 100000, 5, || { let mut s = 0u64; for i in 0..100000 { let k = if i % 2 == 0 { "text/plain" } else { "image/png" }; s += by_mime.get(k).map(Vec::len).unwrap_or(0) as u64 + defaults.get(k).map(Vec::len).unwrap_or(0) as u64; } s });
    // app -> mimes, scan cost if no reverse index
    bench("mime -> apps by scanning every app's MimeType list", 1, 50, || parsed.iter().filter(|d| d.entry.list("MimeType").iter().any(|m| m == "image/png")).count() as u64);

    // ---- PATH lookup
    let path = std::env::var("PATH").unwrap();
    let dirs: Vec<&str> = path.split(':').collect();
    let argv0s: Vec<String> = parsed.iter().filter_map(|d| d.entry.get("Exec").and_then(|e| e.split_whitespace().next()).map(String::from)).collect();
    println!("== PATH: {} dirs, {} Exec argv0", dirs.len(), argv0s.len());
    bench("which (stat each PATH dir until found)", argv0s.len(), 20, || {
        let mut s = 0u64; for a in &argv0s { if a.starts_with('/') { s += Path::new(a).exists() as u64; continue }
            for d in &dirs { if std::fs::metadata(format!("{d}/{a}")).is_ok() { s += 1; break } } } s });
    // command list: read all PATH dirs
    let (cmds, t) = timed(|| { let mut set = BTreeSet::new(); for d in &dirs { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { set.insert(e.file_name().to_string_lossy().to_string()); } } } set });
    println!("   listing all PATH dirs: {:.2} ms, {} distinct names", t.as_secs_f64() * 1e3, cmds.len());
    let (_, t) = timed(|| { let mut c = 0; for d in &dirs { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { if std::fs::metadata(e.path()).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0).unwrap_or(false) { c += 1 } } } } c });
    println!("   listing + stat every PATH entry (is executable): {:.2} ms", t.as_secs_f64() * 1e3);
    // argv0 -> app reverse index
    let by_cmd: HashMap<String, usize> = argv0s.iter().enumerate().map(|(i, a)| (a.rsplit('/').next().unwrap().to_string(), i)).collect();
    let overlap = cmds.iter().filter(|c| by_cmd.contains_key(*c)).count();
    println!("   apps whose Exec argv0 is also a PATH command: {overlap} of {}", by_cmd.len());

    // ---- running processes
    let procs = || -> Vec<u32> { std::fs::read_dir("/proc").unwrap().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect() };
    let pids = procs();
    println!("== /proc: {} processes", pids.len());
    bench("list /proc", pids.len(), 20, || procs().len() as u64);
    bench("read /proc/PID/comm", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok()).count() as u64);
    bench("read /proc/PID/cmdline", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read(format!("/proc/{p}/cmdline")).ok()).map(|v| v.len() as u64).sum());
    bench("readlink /proc/PID/exe", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_link(format!("/proc/{p}/exe")).ok()).count() as u64);
    bench("read /proc/PID/stat", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/stat")).ok()).count() as u64);
    bench("read /proc/PID/status", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/status")).ok()).count() as u64);
    bench("read /proc/PID/environ (own user)", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read(format!("/proc/{p}/environ")).ok()).count() as u64);
    bench("readlink /proc/PID/cwd", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_link(format!("/proc/{p}/cwd")).ok()).count() as u64);
    bench("read_dir /proc/PID/fd (count)", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_dir(format!("/proc/{p}/fd")).ok()).map(|r| r.count() as u64).sum());
    bench("read /proc/PID/io", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/io")).ok()).count() as u64);
    bench("read /proc/PID/smaps_rollup", pids.len(), 20, || procs().iter().filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/smaps_rollup")).ok()).count() as u64);
    let me = std::process::id();
    bench("self: /proc/self/{stat,statm,status,cmdline,cwd,exe} (one run, 6 reads)", 1, 200, || {
        let mut s = 0u64; for f in ["stat", "statm", "status", "cmdline"] { s += std::fs::read(format!("/proc/{me}/{f}")).map(|v| v.len() as u64).unwrap_or(0); }
        s += std::fs::read_link(format!("/proc/{me}/cwd")).is_ok() as u64 + std::fs::read_link(format!("/proc/{me}/exe")).is_ok() as u64; s });
    // running apps match: set of argv0 basenames in running processes
    let running = |_: ()| -> u64 { let mut c = 0; for p in procs() { if let Ok(v) = std::fs::read(format!("/proc/{p}/cmdline")) { let a0 = v.split(|b| *b == 0).next().unwrap_or(&[]); let s = String::from_utf8_lossy(a0); if by_cmd.contains_key(s.rsplit('/').next().unwrap_or("")) { c += 1 } } } c };
    bench("which apps are running (cmdline argv0 vs Exec argv0)", by_cmd.len(), 20, || running(()));
    println!("   apps running right now by that match: {}", running(()));
}
