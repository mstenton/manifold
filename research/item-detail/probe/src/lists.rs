//! Walk a root with Manifold's rules (.hidden(false), default ignores, gitignore
//! honoured), and write the file list (paths only) to a scratch file.
use crate::util::*;
use ignore::WalkBuilder;
use ignore::gitignore::GitignoreBuilder;
use std::io::Write;
use std::path::Path;

const DEFAULT_IGNORES: &[&str] = &[".git", ".cache", ".local/share/Trash", ".Trash", ".cargo/registry", ".rustup", ".npm", "node_modules", "target", "__pycache__"];

pub fn run(a: &[String]) {
    let root = &a[0];
    let out = &a[1];
    let cap: usize = a.get(2).map(|s| s.parse().unwrap()).unwrap_or(usize::MAX);
    let mut b = GitignoreBuilder::new(root);
    for p in DEFAULT_IGNORES { b.add_line(None, p).unwrap(); }
    let ig = b.build().unwrap();
    let (res, took) = timed(|| {
        let w = WalkBuilder::new(root).hidden(false).require_git(false).follow_links(false)
            .filter_entry(move |e| { if e.depth() == 0 { return true; }
                let d = e.file_type().is_some_and(|t| t.is_dir());
                !ig.matched(e.path(), d).is_ignore() }).build();
        let mut files = Vec::new(); let mut dirs = 0usize; let mut other = 0usize;
        for e in w.flatten() {
            if e.depth() == 0 { continue; }
            match e.file_type() { Some(t) if t.is_dir() => dirs += 1, Some(t) if t.is_file() => { if files.len() < cap { files.push(e.into_path()); } } _ => other += 1 }
        }
        (files, dirs, other)
    });
    let (files, dirs, other) = res;
    let mut f = std::io::BufWriter::new(std::fs::File::create(out).unwrap());
    for p in &files { if let Some(s) = p.to_str() { writeln!(f, "{s}").unwrap(); } }
    println!("{root}: files={} dirs={dirs} other={other} walk={:.2}s (single thread, first run of this process)", files.len(), took.as_secs_f64());
    let _ = Path::new(root);
}
