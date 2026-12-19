//! Audio / image metadata and in-memory thumbnails.
use crate::util::*;
use std::path::Path;

pub fn run(a: &[String]) {
    let files = read_list(&a[0]);
    let ext = |f: &str| f.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default();
    let pick = |exts: &[&str]| -> Vec<String> { files.iter().filter(|f| exts.contains(&ext(f).as_str())).cloned().collect() };
    println!("== metadata over {}", a[0].rsplit('/').next().unwrap());
    let audio = pick(&["flac", "ogg", "mp3", "m4a", "opus"]);
    let png = pick(&["png"]); let jpg = pick(&["jpg", "jpeg"]);
    println!("   audio {} png {} jpg {}", audio.len(), png.len(), jpg.len());
    use lofty::prelude::*;
    use lofty::config::{ParseOptions, ParsingMode};
    if !audio.is_empty() {
        let n = audio.len();
        bench("lofty read tags + properties (default)", n, 5, || audio.iter().filter(|f| lofty::read_from_path(f).is_ok()).count() as u64);
        bench("lofty tags only (read_properties(false))", n, 5, || audio.iter().filter(|f| { lofty::probe::Probe::open(f).and_then(|p| Ok(p.options(ParseOptions::new().parsing_mode(ParsingMode::Relaxed).read_properties(false)))).and_then(|p| p.read()).is_ok() }).count() as u64);
        bench("lofty properties only (read_tags(false))", n, 5, || audio.iter().filter(|f| { lofty::probe::Probe::open(f).and_then(|p| Ok(p.options(ParseOptions::new().read_tags(false)))).and_then(|p| p.read()).is_ok() }).count() as u64);
        let mut with_tag = 0; let mut with_title = 0; let mut dur = 0f64;
        for f in &audio { if let Ok(t) = lofty::read_from_path(f) { if t.primary_tag().is_some() { with_tag += 1 } if t.primary_tag().and_then(|x| x.title()).is_some() { with_title += 1 } dur += t.properties().duration().as_secs_f64(); } }
        println!("   {with_tag}/{n} have a tag, {with_title} have a title; total duration {:.0} min", dur / 60.0);
    }
    if !png.is_empty() {
        bench("imagesize::size (png/jpg header)", png.len(), 10, || png.iter().filter(|f| imagesize::size(f).is_ok()).count() as u64);
        bench("image: decode png fully (no resize)", png.len().min(60), 3, || png.iter().take(60).filter(|f| image::open(f).is_ok()).count() as u64);
        bench("image: decode + resize to 128px (thumbnail, in memory)", png.len().min(60), 3, || png.iter().take(60).filter(|f| image::open(f).map(|i| i.thumbnail(128, 128)).is_ok()).count() as u64);
        let (mut w, mut h) = (0usize, 0usize); let mut c = 0; for f in &png { if let Ok(s) = imagesize::size(f) { w += s.width; h += s.height; c += 1 } }
        println!("   png avg size {}x{}", w / c.max(1), h / c.max(1));
    }
    if !jpg.is_empty() {
        bench("imagesize::size (jpg)", jpg.len(), 10, || jpg.iter().filter(|f| imagesize::size(f).is_ok()).count() as u64);
        bench("kamadak-exif read_from_container", jpg.len(), 10, || jpg.iter().filter(|f| std::fs::File::open(f).ok().and_then(|fh| exif::Reader::new().read_from_container(&mut std::io::BufReader::new(fh)).ok()).is_some()).count() as u64);
        bench("image: decode + resize jpg to 128px", jpg.len().min(30), 3, || jpg.iter().take(30).filter(|f| image::open(f).map(|i| i.thumbnail(128, 128)).is_ok()).count() as u64);
    }
    let _ = Path::new("");
}

/// Cold-content variants (pages evicted with posix_fadvise before each pass).
pub fn cold(a: &[String]) {
    use std::os::fd::AsRawFd;
    let files = read_list(&a[0]);
    let ext = |f: &str| f.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default();
    let evict = |fs: &[String]| for p in fs { if let Ok(f) = std::fs::File::open(p) { unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED); } } };
    let sets: Vec<(&str, Vec<String>)> = vec![
        ("audio", files.iter().filter(|f| ["flac", "ogg", "mp3"].contains(&ext(f).as_str())).cloned().collect()),
        ("png", files.iter().filter(|f| ext(f) == "png").cloned().collect()),
    ];
    for (name, set) in sets { if set.is_empty() { continue }
        let n = set.len();
        for cold in [true, false] {
            let mut ts = Vec::new();
            for _ in 0..5 { if cold { evict(&set) }
                let (_, t) = timed(|| set.iter().filter(|f| if name == "audio" { lofty::read_from_path(f).is_ok() } else { imagesize::size(f).is_ok() }).count());
                ts.push(t.as_secs_f64()); }
            ts.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!("{name:<6} {} {:<5} n={n:<5} total med {:>8.2} ms p95 {:>8.2} ms | per file {:>8.2} us", if name == "audio" { "lofty tags+props" } else { "imagesize      " }, if cold { "COLD" } else { "warm" }, pct(&ts, 0.5) * 1e3, pct(&ts, 0.95) * 1e3, pct(&ts, 0.5) / n as f64 * 1e6);
        } }
}
