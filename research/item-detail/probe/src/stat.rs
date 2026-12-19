//! stat family, dirent, xattr costs over a path list.
use crate::util::*;
use std::ffi::CString;
use std::os::unix::fs::MetadataExt;

pub fn run(a: &[String]) {
    let paths = read_list(&a[0]);
    let reps: usize = a.get(1).map(|s| s.parse().unwrap()).unwrap_or(5);
    let n = paths.len();
    println!("== stat over {} ({} files)", a[0].rsplit('/').next().unwrap(), n);
    let c: Vec<CString> = paths.iter().map(|p| CString::new(p.as_str()).unwrap()).collect();
    // first pass (whatever state the kernel caches are in)
    bench("lstat (std symlink_metadata)", n, reps, || {
        let mut s = 0u64;
        for p in &paths { if let Ok(m) = std::fs::symlink_metadata(p) { s += m.size(); } }
        s
    });
    bench("stat (std metadata, follows links)", n, reps, || {
        let mut s = 0u64;
        for p in &paths { if let Ok(m) = std::fs::metadata(p) { s += m.size(); } }
        s
    });
    let statx = |mask: u32, flags: i32| {
        let mut s = 0u64;
        for p in &c {
            unsafe {
                let mut b: libc::statx = std::mem::zeroed();
                if libc::statx(libc::AT_FDCWD, p.as_ptr(), libc::AT_SYMLINK_NOFOLLOW | flags, mask, &mut b) == 0 { s += b.stx_size; }
            }
        }
        s
    };
    bench("statx mask=SIZE|MTIME|MODE", n, reps, || statx(libc::STATX_SIZE | libc::STATX_MTIME | libc::STATX_MODE, 0));
    bench("statx mask=ALL", n, reps, || statx(libc::STATX_ALL, 0));
    bench("statx mask=BASIC|BTIME", n, reps, || statx(libc::STATX_BASIC_STATS | libc::STATX_BTIME, 0));
    bench("statx mask=SIZE|MTIME|MODE DONT_SYNC", n, reps, || statx(libc::STATX_SIZE | libc::STATX_MTIME | libc::STATX_MODE, libc::AT_STATX_DONT_SYNC));
    bench("access(R_OK) (is readable)", n, reps, || {
        let mut s = 0; for p in &c { if unsafe { libc::access(p.as_ptr(), libc::R_OK) } == 0 { s += 1; } } s
    });
    bench("readlink (symlink target; errors for non-links)", n, reps, || {
        let mut buf = [0u8; 4096]; let mut s = 0u64;
        for p in &c { let r = unsafe { libc::readlink(p.as_ptr(), buf.as_mut_ptr() as *mut _, 4096) }; if r > 0 { s += 1 } } s
    });
    // xattr
    let (mut with_x, mut total_names) = (0usize, 0usize);
    bench("listxattr (any xattrs?)", n, reps, || {
        let mut s = 0u64; let mut buf = [0u8; 4096];
        with_x = 0; total_names = 0;
        for p in &c { let r = unsafe { libc::llistxattr(p.as_ptr(), buf.as_mut_ptr() as *mut _, 4096) }; if r > 0 { with_x += 1; total_names += buf[..r as usize].iter().filter(|&&b| b == 0).count(); s += r as u64 } }
        s
    });
    println!("   files with any xattr: {with_x} ({} names)", total_names);
    let nm = CString::new("user.xdg.tags").unwrap();
    bench("getxattr user.xdg.tags (one name, usually absent)", n, reps, || {
        let mut buf = [0u8; 256]; let mut s = 0u64;
        for p in &c { let r = unsafe { libc::lgetxattr(p.as_ptr(), nm.as_ptr(), buf.as_mut_ptr() as *mut _, 256) }; if r > 0 { s += 1 } } s
    });
    // open+close (cost floor for anything that reads contents)
    bench("open+close O_RDONLY", n, reps, || {
        let mut s = 0u64;
        for p in &c { let fd = unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) }; if fd >= 0 { s += 1; unsafe { libc::close(fd) }; } } s
    });
    // distribution of what we learned
    let (mut sz, mut hidden, mut exec, mut links, mut big) = (0u64, 0, 0, 0, 0);
    let mut exts = std::collections::HashMap::<String, usize>::new();
    for p in &paths {
        if let Ok(m) = std::fs::symlink_metadata(p) {
            sz += m.size(); if m.mode() & 0o111 != 0 { exec += 1 } if m.file_type().is_symlink() { links += 1 } if m.size() > 1 << 20 { big += 1 }
        }
        let name = p.rsplit('/').next().unwrap();
        if name.starts_with('.') { hidden += 1 }
        *exts.entry(name.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default()).or_default() += 1;
    }
    let mut e: Vec<_> = exts.into_iter().collect(); e.sort_by(|a, b| b.1.cmp(&a.1));
    println!("   total {} MB, exec {exec}, symlinks {links}, >1MiB {big}, dotfiles {hidden}; top ext {:?}", sz >> 20, &e[..e.len().min(8)]);
}

/// Random order, and readdir with/without per-entry stat, and threads.
pub fn run2(a: &[String]) {
    let paths = read_list(&a[0]);
    let n = paths.len();
    println!("== order/readdir over {} ({n} files)", a[0].rsplit('/').next().unwrap());
    // deterministic shuffle (xorshift)
    let mut idx: Vec<usize> = (0..n).collect();
    let mut x = 88172645463325252u64;
    for i in (1..n).rev() { x ^= x << 13; x ^= x >> 7; x ^= x << 17; idx.swap(i, (x % (i as u64 + 1)) as usize); }
    bench("lstat, walk order", n, 5, || paths.iter().filter_map(|p| std::fs::symlink_metadata(p).ok()).map(|m| m.size()).sum());
    bench("lstat, random order", n, 5, || idx.iter().filter_map(|&i| std::fs::symlink_metadata(&paths[i]).ok()).map(|m| m.size()).sum());
    // directories
    let mut dirs: Vec<&str> = paths.iter().filter_map(|p| p.rsplit_once('/').map(|x| x.0)).collect();
    dirs.sort(); dirs.dedup();
    println!("   {} directories hold the files", dirs.len());
    bench("read_dir names only", n, 5, || {
        let mut s = 0u64; for d in &dirs { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { s += e.file_name().len() as u64; } } } s });
    bench("read_dir + DirEntry::file_type (provider today)", n, 5, || {
        let mut s = 0u64; for d in &dirs { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { s += e.file_type().map(|t| t.is_dir() as u64).unwrap_or(0); } } } s });
    bench("read_dir + DirEntry::metadata (fstatat)", n, 5, || {
        let mut s = 0u64; for d in &dirs { if let Ok(rd) = std::fs::read_dir(d) { for e in rd.flatten() { s += e.metadata().map(|m| m.size()).unwrap_or(0); } } } s });
    // 4 threads statting (the provider uses 4 walk workers)
    for threads in [1usize, 4] {
        bench(&format!("lstat, {threads} threads"), n, 5, || {
            let chunk = n.div_ceil(threads);
            std::thread::scope(|sc| {
                let hs: Vec<_> = paths.chunks(chunk).map(|c| sc.spawn(move || c.iter().filter_map(|p| std::fs::symlink_metadata(p).ok()).map(|m| m.size()).sum::<u64>())).collect();
                hs.into_iter().map(|h| h.join().unwrap()).sum()
            })
        });
    }
}
