//! Mime detection: by name and by content, several crates.
use crate::util::*;
use std::collections::HashMap;
use std::path::Path;

pub fn run(a: &[String]) {
    let paths = read_list(&a[0]);
    let n = paths.len();
    let reps: usize = a.get(1).map(|s| s.parse().unwrap()).unwrap_or(5);
    println!("== mime over {} ({n} files)", a[0].rsplit('/').next().unwrap());

    // ---- by name
    let (_, t) = timed(|| mime_guess::from_path("x.png").first_raw());
    println!("mime_guess: first call {:.1} us", t.as_secs_f64() * 1e6);
    bench("mime_guess::from_path (static table)", n, reps, || {
        paths.iter().filter_map(|p| mime_guess::from_path(p).first_raw()).count() as u64 });

    let (db, t) = timed(xdg_mime::SharedMimeInfo::new);
    println!("xdg-mime SharedMimeInfo::new(): {:.2} ms (parses /usr/share/mime/*.xml, globs, magic, aliases, subclasses)", t.as_secs_f64() * 1e3);
    bench("xdg-mime get_mime_types_from_file_name (globs only)", n, reps, || {
        paths.iter().filter(|p| { let name = p.rsplit('/').next().unwrap();
            !db.get_mime_types_from_file_name(name).is_empty() }).count() as u64 });
    bench("xdg-mime guess by path (globs + magic if needed)", n, reps, || {
        paths.iter().filter(|p| !db.guess_mime_type().path(Path::new(p)).guess().mime_type().to_string().is_empty()).count() as u64 });

    // ---- by content
    let (_, t) = timed(|| tree_magic_mini::from_filepath(Path::new(&paths[0])));
    println!("tree_magic_mini: first call {:.2} ms (loads db lazily)", t.as_secs_f64() * 1e3);
    bench("tree_magic_mini::from_filepath (content)", n, reps, || {
        paths.iter().filter(|p| tree_magic_mini::from_filepath(Path::new(p)).is_some()).count() as u64 });

    bench("infer::get_from_path (content, ~190 types)", n, reps, || {
        paths.iter().filter(|p| infer::get_from_path(p).ok().flatten().is_some()).count() as u64 });

    bench("file-format::from_file (content)", n, reps, || {
        paths.iter().filter(|p| file_format::FileFormat::from_file(p).is_ok()).count() as u64 });

    let (cookie, t) = timed(|| {
        let c = magic::Cookie::open(magic::cookie::Flags::MIME_TYPE).unwrap();
        c.load(&Default::default()).unwrap()
    });
    println!("libmagic open+load default db: {:.2} ms", t.as_secs_f64() * 1e3);
    bench("libmagic (magic crate) MIME_TYPE from file", n, reps, || {
        paths.iter().filter(|p| cookie.file(p).is_ok()).count() as u64 });

    // read only first 4 KiB ourselves, then buffer APIs (what a cache-friendly design would do)
    use std::io::Read;
    let read_head = |p: &str, buf: &mut [u8]| -> usize { std::fs::File::open(p).and_then(|mut f| f.read(buf)).unwrap_or(0) };
    bench("read first 4 KiB only (the I/O floor)", n, reps, || {
        let mut b = [0u8; 4096]; paths.iter().map(|p| read_head(p, &mut b) as u64).sum() });
    bench("  + libmagic on buffer", n, reps, || {
        let mut b = [0u8; 4096]; paths.iter().filter(|p| { let k = read_head(p, &mut b); cookie.buffer(&b[..k]).is_ok() }).count() as u64 });
    bench("  + infer on buffer", n, reps, || {
        let mut b = [0u8; 4096]; paths.iter().filter(|p| { let k = read_head(p, &mut b); infer::get(&b[..k]).is_some() }).count() as u64 });

    // ---- agreement
    let mut by_ext: HashMap<String, HashMap<&'static str, usize>> = HashMap::new();
    let mut agree = (0usize, 0usize, 0usize, 0usize); // guess==xdg glob, guess==libmagic, xdg==libmagic, total
    let mut unknown_name = 0usize; let mut unknown_magic = 0usize;
    for p in &paths {
        let name = p.rsplit('/').next().unwrap();
        let g = mime_guess::from_path(p).first_raw();
        let _ = name; let x = db.guess_mime_type().path(Path::new(p)).guess().mime_type().to_string();
        let m = cookie.file(p).ok();
        agree.3 += 1;
        if g.is_none() { unknown_name += 1 }
        if m.as_deref().is_none_or(|s| s == "application/octet-stream" || s == "inode/x-empty") { unknown_magic += 1 }
        if g == Some(x.as_str()) { agree.0 += 1 }
        if g.is_some() && g == m.as_deref() { agree.1 += 1 }
        if m.as_deref() == Some(x.as_str()) { agree.2 += 1 }
        let _ = &mut by_ext;
    }
    println!("   agreement: mime_guess==xdg-path {}/{}, mime_guess==libmagic {}/{}, xdg-path==libmagic {}/{}; no name-mime {} ; magic unknown {}", agree.0, agree.3, agree.1, agree.3, agree.2, agree.3, unknown_name, unknown_magic);
    // top disagreements name vs libmagic
    let mut dis: HashMap<(String, String), usize> = HashMap::new();
    for p in &paths {
        let name = p.rsplit('/').next().unwrap();
        let _ = name; let x = db.guess_mime_type().path(Path::new(p)).guess().mime_type().to_string();
        let m = cookie.file(p).unwrap_or_default();
        if x != m { *dis.entry((x, m)).or_default() += 1; }
    }
    let mut d: Vec<_> = dis.into_iter().collect(); d.sort_by(|a, b| b.1.cmp(&a.1));
    for ((x, m), c) in d.iter().take(8) { println!("   xdg-path says {x:<34} libmagic says {m:<34} x{c}"); }
}

/// Cold file *content*: evict the files' pages (posix_fadvise DONTNEED works on
/// clean pages without root), then read the first 4 KiB. Dentries and inodes
/// stay cached, so this is "cold data, warm metadata".
pub fn cold(a: &[String]) {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let paths = read_list(&a[0]);
    let n = paths.len();
    let reps: usize = a.get(1).map(|s| s.parse().unwrap()).unwrap_or(5);
    println!("== cold content over {} ({n} files)", a[0].rsplit('/').next().unwrap());
    let evict = |paths: &[String]| for p in paths { if let Ok(f) = std::fs::File::open(p) { unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED); } } };
    let head = |p: &str, b: &mut [u8]| std::fs::File::open(p).and_then(|mut f| f.read(b)).unwrap_or(0) as u64;
    for round in ["cold (evicted before the pass)", "warm (immediately again)"] {
        let mut ts = Vec::new();
        for _ in 0..reps {
            if round.starts_with("cold") { evict(&paths); }
            let mut b = [0u8; 4096];
            let (_, t) = timed(|| paths.iter().map(|p| head(p, &mut b)).sum::<u64>());
            ts.push(t.as_secs_f64());
        }
        ts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("read 4 KiB head, {round:<34} total med {:>8.2} ms p95 {:>8.2} ms | per file med {:>7.2} us", pct(&ts, 0.5) * 1e3, pct(&ts, 0.95) * 1e3, pct(&ts, 0.5) / n as f64 * 1e6);
    }
    // whole-file small read (tags): first 64 KiB
    let mut ts = Vec::new();
    for _ in 0..reps { evict(&paths); let mut b = vec![0u8; 65536]; let (_, t) = timed(|| paths.iter().map(|p| head(p, &mut b)).sum::<u64>()); ts.push(t.as_secs_f64()); }
    ts.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("read 64 KiB head, cold                           total med {:>8.2} ms p95 {:>8.2} ms | per file med {:>7.2} us", pct(&ts, 0.5) * 1e3, pct(&ts, 0.95) * 1e3, pct(&ts, 0.5) / n as f64 * 1e6);
}
