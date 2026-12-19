//! The commands domain: history, PATH names, tldr/man coverage, package owner.
//! Prints counts and timings only, never command text.
use crate::util::*;
use std::collections::{HashMap, HashSet};

pub fn run(_a: &[String]) {
    let home = std::env::var("HOME").unwrap();
    println!("== commands");
    // shell history: extended zsh format ": 1700000000:0;cmd"
    let hist = format!("{home}/.zsh_history");
    let (lines, t) = timed(|| std::fs::read(&hist).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default());
    println!("zsh history: {} bytes, {} lines, read {:.2} ms", lines.len(), lines.lines().count(), t.as_secs_f64() * 1e3);
    let parse = |text: &str| -> (HashMap<String, u32>, HashMap<String, u32>) {
        let mut by_line: HashMap<String, u32> = HashMap::new(); let mut by_arg0: HashMap<String, u32> = HashMap::new();
        for l in text.lines() { let cmd = l.strip_prefix(": ").and_then(|r| r.split_once(';')).map(|x| x.1).unwrap_or(l);
            if cmd.trim().is_empty() { continue }
            *by_line.entry(cmd.to_string()).or_default() += 1;
            if let Some(a0) = cmd.split_whitespace().next() { *by_arg0.entry(a0.to_string()).or_default() += 1; } }
        (by_line, by_arg0) };
    bench("parse history into line counts + argv0 counts", lines.lines().count(), 5, || { let (a, b) = parse(&lines); (a.len() + b.len()) as u64 });
    let (by_line, by_arg0) = parse(&lines);
    println!("   distinct lines {}, distinct argv0 {}", by_line.len(), by_arg0.len());
    // PATH
    let path = std::env::var("PATH").unwrap();
    let mut names: HashSet<String> = HashSet::new();
    for d in path.split(':') { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { names.insert(e.file_name().to_string_lossy().to_string()); } } }
    let known = by_arg0.keys().filter(|k| names.contains(*k)).count();
    println!("   PATH names {}; history argv0 that are PATH commands {known} of {}", names.len(), by_arg0.len());
    // tldr
    let roots = [format!("{home}/.cache/tealdeer/tldr-pages/pages.en/common"), format!("{home}/.cache/tealdeer/tldr-pages/pages.en/linux")];
    let nm: Vec<&String> = names.iter().collect();
    let found = |n: &str| roots.iter().map(|r| format!("{r}/{n}.md")).find(|p| std::path::Path::new(p).exists());
    bench("tldr page exists? (2 stats per PATH name)", nm.len(), 5, || nm.iter().filter(|n| found(n).is_some()).count() as u64);
    let with = nm.iter().filter(|n| found(n).is_some()).count();
    println!("   tldr covers {with} of {} PATH names", nm.len());
    bench("tldr: read page, take description line", with, 5, || nm.iter().filter_map(|n| found(n)).filter_map(|p| std::fs::read_to_string(p).ok()).filter_map(|t| t.lines().find(|l| l.starts_with("> ")).map(|l| l.len() as u64)).sum());
    // man coverage
    let man = |n: &str| ["1", "8"].iter().any(|s| std::path::Path::new(&format!("/usr/share/man/man{s}/{n}.{s}.gz")).exists());
    bench("man page exists? (stat man1, man8)", nm.len(), 5, || nm.iter().filter(|n| man(n)).count() as u64);
    println!("   man pages for {} of {} PATH names", nm.iter().filter(|n| man(n)).count(), nm.len());
    // pacman: path -> package
    let (idx, t) = timed(|| { let mut m: HashMap<String, String> = HashMap::new();
        for e in std::fs::read_dir("/var/lib/pacman/local").unwrap().flatten() { let pk = e.file_name().to_string_lossy().to_string();
            if let Ok(t) = std::fs::read_to_string(e.path().join("files")) { for l in t.lines() { if l.starts_with("usr/bin/") && !l.ends_with('/') { m.insert(l.to_string(), pk.clone()); } } } } m });
    println!("pacman local db: read every package's files list and index usr/bin/*: {:.1} ms, {} binaries -> package (heap ~{} KiB)", t.as_secs_f64() * 1e3, idx.len(), idx.iter().map(|(k, v)| k.len() + v.len() + 48).sum::<usize>() / 1024);
    bench("pacman index rebuild", idx.len(), 5, || { let mut c = 0u64; for e in std::fs::read_dir("/var/lib/pacman/local").unwrap().flatten() { if let Ok(t) = std::fs::read_to_string(e.path().join("files")) { c += t.lines().filter(|l| l.starts_with("usr/bin/")).count() as u64; } } c });
}
