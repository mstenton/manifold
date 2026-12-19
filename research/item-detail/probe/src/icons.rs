//! Icon index, mime->icon, thumbnails.
use crate::util::*;
use std::collections::HashMap;
use std::path::Path;

pub fn run(a: &[String]) {
    let files = read_list(&a[0]);
    println!("== icons/thumbnails over {} ({} files)", a[0].rsplit('/').next().unwrap(), files.len());
    // ---- an icon index built once: name -> [(size dir, path)]
    let themes = ["/usr/share/icons/Adwaita", "/usr/share/icons/AdwaitaLegacy", "/usr/share/icons/hicolor"];
    let build = || -> HashMap<String, Vec<String>> {
        let mut m: HashMap<String, Vec<String>> = HashMap::new();
        for t in themes { walk(Path::new(t), &mut |p| { if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            if matches!(p.extension().and_then(|e| e.to_str()), Some("png" | "svg")) { m.entry(stem.to_string()).or_default().push(p.to_string_lossy().to_string()); } } }); }
        m };
    fn walk(d: &Path, f: &mut dyn FnMut(&Path)) { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { let p = e.path(); match e.file_type() { Ok(t) if t.is_dir() => walk(&p, f), Ok(_) => f(&p), _ => {} } } } }
    let (idx, t) = timed(build);
    let paths: usize = idx.values().map(Vec::len).sum();
    let bytes: usize = idx.iter().map(|(k, v)| k.len() + 24 + v.iter().map(|p| p.len() + 24).sum::<usize>()).sum();
    println!("icon index (3 themes, every png/svg): built in {:.1} ms, {} names, {paths} files, ~{} KiB", t.as_secs_f64() * 1e3, idx.len(), bytes / 1024);
    bench("icon index rebuild", 1, 10, || build().len() as u64);
    bench("icon index lookup by name (HashMap)", 1000, 20, || (0..1000).filter(|i| idx.contains_key(if i % 2 == 0 { "text-x-generic" } else { "firefox" })).count() as u64);

    // ---- mime -> icon names
    let generic: HashMap<String, String> = std::fs::read_to_string("/usr/share/mime/generic-icons").unwrap().lines().filter_map(|l| l.split_once(':').map(|(m, i)| (m.to_string(), i.to_string()))).collect();
    let db = xdg_mime::SharedMimeInfo::new();
    // the mimes in this set, by xdg-mime
    let mut mimes: HashMap<String, usize> = HashMap::new();
    let (_, t) = timed(|| for f in &files { let m = db.guess_mime_type().path(Path::new(f)).guess().mime_type().to_string(); *mimes.entry(m).or_default() += 1; });
    println!("distinct mimes in the set: {} (xdg-mime over all files {:.1} ms)", mimes.len(), t.as_secs_f64() * 1e3);
    let icon_for = |mime: &str| -> Option<&str> {
        let n1 = mime.replace('/', "-");
        if idx.contains_key(&n1) { return idx.get_key_value(&n1).map(|(k, _)| k.as_str()) }
        generic.get(mime).and_then(|g| idx.get_key_value(g.as_str()).map(|(k, _)| k.as_str()))
    };
    let mut exact = 0; let mut generic_hit = 0; let mut none = 0usize; let mut files_none = 0usize;
    for (m, c) in &mimes { let n1 = m.replace('/', "-");
        if idx.contains_key(&n1) { exact += 1 } else if generic.get(m).is_some_and(|g| idx.contains_key(g.as_str())) { generic_hit += 1 } else { none += 1; files_none += c } }
    println!("   mime -> icon: exact theme icon for {exact} mimes, generic-icons fallback for {generic_hit}, none for {none} mimes ({files_none} files)");
    bench("mime -> icon name -> theme path (per file, with the HashMap)", files.len(), 10, || files.iter().filter(|_| true).map(|_| icon_for("text/plain").is_some() as u64).sum());
    // freedesktop-icons for mime icons (per distinct mime)
    let names: Vec<String> = mimes.keys().map(|m| m.replace('/', "-")).collect();
    bench("freedesktop-icons lookup per distinct mime icon (48px)", names.len(), 5, || names.iter().filter(|n| freedesktop_icons::lookup(n).with_size(48).with_theme("Adwaita").find().is_some()).count() as u64);

    // ---- thumbnails (freedesktop thumbnail spec: md5(file URI) in ~/.cache/thumbnails/{normal,large})
    use md5::{Digest, Md5};
    let home = std::env::var("HOME").unwrap();
    let uri = |p: &str| format!("file://{}", p.bytes().map(|b| if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>());
    bench("thumbnail path: percent-encode URI + md5", files.len(), 10, || files.iter().map(|f| { let h = Md5::digest(uri(f).as_bytes()); h[0] as u64 }).sum());
    bench("thumbnail exists? md5 + stat (cache dir is empty here)", files.len(), 10, || files.iter().filter(|f| { let h = Md5::digest(uri(f).as_bytes()); let hex: String = h.iter().map(|b| format!("{b:02x}")).collect(); std::fs::metadata(format!("{home}/.cache/thumbnails/normal/{hex}.png")).is_ok() }).count() as u64);
}
