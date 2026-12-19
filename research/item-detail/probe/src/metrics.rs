//! What each metric source costs to read (open+read), one reading.
use crate::util::*;
use std::path::PathBuf;

pub fn run(_a: &[String]) {
    println!("== metrics sources: cost of one reading (open+read+close)");
    let rd = |p: &str| std::fs::read(p).map(|v| v.len() as u64).unwrap_or(0);
    let fixed = ["/proc/stat", "/proc/meminfo", "/proc/loadavg", "/proc/uptime", "/proc/net/dev", "/proc/diskstats", "/proc/vmstat", "/proc/pressure/cpu", "/proc/pressure/memory", "/proc/pressure/io", "/proc/cpuinfo", "/proc/interrupts", "/proc/swaps", "/proc/mounts", "/proc/self/mountinfo", "/sys/class/thermal/thermal_zone0/temp", "/sys/block/nvme0n1/stat", "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"];
    for f in fixed { let sz = std::fs::read(f).map(|v| v.len()).unwrap_or(0); if sz == 0 && std::fs::metadata(f).is_err() { println!("{f:<56} absent"); continue }
        bench(&format!("{f} ({sz} B)"), 1, 200, || (0..20).map(|_| rd(f)).sum()); }
    println!("   (above: total is 20 reads; divide by 20 -- per-read shown below)");
    for f in fixed { if std::fs::metadata(f).is_err() { continue }
        let mut t = Vec::new(); for _ in 0..300 { let s = std::time::Instant::now(); let _ = rd(f); t.push(s.elapsed().as_secs_f64() * 1e6); }
        t.sort_by(|a, b| a.partial_cmp(b).unwrap()); println!("   {f:<56} per read: median {:>7.1} us p95 {:>7.1} us", pct(&t, 0.5), pct(&t, 0.95)); }
    // hwmon inputs
    let mut inputs: Vec<(String, PathBuf)> = Vec::new();
    for h in std::fs::read_dir("/sys/class/hwmon").unwrap().flatten() {
        let name = std::fs::read_to_string(h.path().join("name")).unwrap_or_default().trim().to_string();
        for e in std::fs::read_dir(h.path()).unwrap().flatten() { let n = e.file_name().to_string_lossy().to_string(); if n.ends_with("_input") || n == "power1_average" || n == "power1_cap" { inputs.push((format!("{name}/{n}"), e.path())); } } }
    inputs.sort();
    println!("   hwmon: {} input files on this machine", inputs.len());
    for (n, p) in &inputs { let mut t = Vec::new(); let mut val = String::new(); for _ in 0..100 { let s = std::time::Instant::now(); let v = std::fs::read_to_string(p); t.push(s.elapsed().as_secs_f64() * 1e6); val = v.map(|x| x.trim().to_string()).unwrap_or("ERR".into()); }
        t.sort_by(|a, b| a.partial_cmp(b).unwrap()); println!("   {n:<40} {val:>10}  median {:>7.1} us p95 {:>7.1} us", pct(&t, 0.5), pct(&t, 0.95)); }
    bench("scan all hwmon dirs (read_dir + names)", 1, 50, || { let mut c = 0; for h in std::fs::read_dir("/sys/class/hwmon").unwrap().flatten() { c += std::fs::read_dir(h.path()).map(|r| r.count()).unwrap_or(0) as u64; let _ = std::fs::read_to_string(h.path().join("name")); } c });
    // statvfs
    for m in ["/", "/home", "/tmp"] { let c = std::ffi::CString::new(m).unwrap(); let mut t = Vec::new(); let mut used = 0u64;
        for _ in 0..300 { let s = std::time::Instant::now(); unsafe { let mut v: libc::statvfs = std::mem::zeroed(); libc::statvfs(c.as_ptr(), &mut v); used = (v.f_blocks - v.f_bfree) * v.f_frsize; } t.push(s.elapsed().as_secs_f64() * 1e6); }
        t.sort_by(|a, b| a.partial_cmp(b).unwrap()); println!("   statvfs {m:<6} used {} GiB: median {:>6.1} us p95 {:>6.1} us", used >> 30, pct(&t, 0.5), pct(&t, 0.95)); }
}
