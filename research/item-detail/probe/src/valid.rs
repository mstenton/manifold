//! What keeping a cached property valid costs: inotify, re-stat of dirs, re-stat of files.
use crate::util::*;
use std::ffi::CString;
use std::io::Write;
use std::os::unix::fs::MetadataExt;

fn slab_kib() -> (u64, u64) {
    let t = std::fs::read_to_string("/proc/meminfo").unwrap();
    let g = |k: &str| t.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse().ok()).unwrap_or(0);
    (g("SUnreclaim:"), g("Slab:"))
}

pub fn run(a: &[String]) {
    let files = read_list(&a[0]);
    let mut dirs: Vec<String> = files.iter().filter_map(|p| p.rsplit_once('/').map(|x| x.0.to_string())).collect();
    dirs.sort(); dirs.dedup();
    let nd = dirs.len();
    println!("== validation over {} : {} files in {nd} directories; max_user_watches {}", a[0].rsplit('/').next().unwrap(), files.len(), std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches").unwrap().trim());
    bench("re-stat every directory (mtime check)", nd, 5, || dirs.iter().filter_map(|d| std::fs::metadata(d).ok()).map(|m| m.mtime() as u64).sum());
    bench("re-stat every file (size+mtime check)", files.len(), 3, || files.iter().filter_map(|d| std::fs::symlink_metadata(d).ok()).map(|m| m.mtime() as u64).sum());

    // inotify: add one watch per directory, measure time and kernel slab growth
    unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        let (u0, s0) = slab_kib();
        let t = std::time::Instant::now();
        let mut ok = 0usize; let mut wds = Vec::new();
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE;
        for d in &dirs { let c = CString::new(d.as_str()).unwrap(); let wd = libc::inotify_add_watch(fd, c.as_ptr(), mask); if wd >= 0 { ok += 1; wds.push(wd) } }
        let el = t.elapsed();
        let (u1, s1) = slab_kib();
        println!("inotify_add_watch x{nd}: {ok} ok in {:.1} ms = {:.2} us/watch (first-time, warm dentries); SUnreclaim +{} KiB, Slab +{} KiB => ~{:.0} B/watch (whole-machine counter, noisy)",
            el.as_secs_f64() * 1e3, el.as_secs_f64() * 1e6 / nd as f64, u1 as i64 - u0 as i64, s1 as i64 - s0 as i64, (u1 as i64 - u0 as i64) as f64 * 1024.0 / ok.max(1) as f64);
        let t = std::time::Instant::now();
        for wd in &wds { libc::inotify_rm_watch(fd, *wd); }
        println!("inotify_rm_watch x{ok}: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        libc::close(fd);
    }
}

/// In a private temp dir: does a dir's mtime change when a child's content changes? How fast
/// does inotify report, and what does an event cost to read?
pub fn events(a: &[String]) {
    let base = std::path::Path::new(&a[0]).join("inotify-test");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let f = base.join("a.txt");
    std::fs::write(&f, b"x").unwrap();
    let m0 = std::fs::metadata(&base).unwrap().mtime_nsec();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(b"more").unwrap();
    let m1 = std::fs::metadata(&base).unwrap().mtime_nsec();
    println!("dir mtime changes when a child's content is appended: {}", m0 != m1);
    let g = base.join("b.txt");
    std::fs::write(&g, b"y").unwrap();
    let m2 = std::fs::metadata(&base).unwrap().mtime_nsec();
    println!("dir mtime changes when a child is created: {}", m1 != m2);
    // chmod
    let before = std::fs::metadata(&base).unwrap().mtime_nsec();
    std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    println!("dir mtime changes on child chmod: {}", before != std::fs::metadata(&base).unwrap().mtime_nsec());
    unsafe {
        let fd = libc::inotify_init1(libc::IN_CLOEXEC);
        let c = CString::new(base.to_str().unwrap()).unwrap();
        libc::inotify_add_watch(fd, c.as_ptr(), libc::IN_CREATE | libc::IN_DELETE | libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM);
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut lat = Vec::new();
        for i in 0..200 {
            let t = std::time::Instant::now();
            std::fs::write(base.join(format!("n{i}")), b"z").unwrap();
            libc::poll(&mut pfd, 1, 1000);
            let mut buf = [0u8; 4096];
            libc::read(fd, buf.as_mut_ptr() as *mut _, 4096);
            lat.push(t.elapsed().as_secs_f64() * 1e6);
        }
        lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("create file -> event readable (includes the write itself): median {:.1} us p95 {:.1} us", pct(&lat, 0.5), pct(&lat, 0.95));
        // burst: 20000 creates, count events read and time to drain
        let t = std::time::Instant::now();
        for i in 0..20000 { std::fs::write(base.join(format!("m{i}")), b"").unwrap(); }
        let wrote = t.elapsed();
        let t = std::time::Instant::now();
        let (mut events, mut bytes) = (0usize, 0usize);
        let mut buf = vec![0u8; 1 << 16];
        pfd.revents = 0;
        let mut ep = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        while libc::poll(&mut ep, 1, 0) > 0 { let n = libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()); if n <= 0 { break } bytes += n as usize; let mut o = 0usize; while o < n as usize { let len = u32::from_ne_bytes(buf[o + 12..o + 16].try_into().unwrap()) as usize; o += 16 + len; events += 1; } }
        println!("burst of 20000 creates (write took {:.0} ms): drained {events} events ({bytes} B) in {:.1} ms = {:.2} us/event", wrote.as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e6 / events.max(1) as f64);
        libc::close(fd);
    }
    std::fs::remove_dir_all(&base).unwrap();
}
