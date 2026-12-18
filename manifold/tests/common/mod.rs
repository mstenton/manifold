//! Shared by the tests that start a daemon: nothing a test starts may outlive
//! it, whether it passed, failed or panicked.
//!
//! Every process a test starts (the daemon, the commands it runs, `manifold
//! rofi`) carries the test's private `XDG_RUNTIME_DIR` in its environment, a
//! directory no other test or real session shares. So "what is left of this
//! test" is exactly the processes whose environment names that directory,
//! and the guard kills their process groups.

#![allow(dead_code)]

use manifold_core::Client;
use manifold_core::signal;
use std::path::Path;

/// Processes (other than this one) whose environment says
/// `XDG_RUNTIME_DIR=<runtime>`.
pub fn leftovers(runtime: &Path) -> Vec<i32> {
    let wanted = format!("XDG_RUNTIME_DIR={}", runtime.display());
    let me = std::process::id() as i32;
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| pid != me)
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/environ"))
                .is_ok_and(|env| env.split(|&b| b == 0).any(|var| var == wanted.as_bytes()))
                && !is_zombie(*pid)
        })
        .collect()
}

fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z "))
}

/// Ask the daemon in `runtime` to shut down (as a reinstall does), then kill
/// every process group left that belongs to this test, and wait until none is.
pub fn reap(runtime: &Path) {
    if let Ok(mut c) = Client::connect(&runtime.join("manifold/manifold.sock"))
        && c.hello("test", "test").is_ok()
    {
        let _ = c.shutdown();
    }
    // SAFETY: getpgrp has no preconditions.
    let mine = unsafe { libc::getpgrp() };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let left = leftovers(runtime);
        if left.is_empty() || std::time::Instant::now() > deadline {
            return;
        }
        for pid in left {
            // Processes this test started (found by their private runtime
            // directory); never this test's own group. `signal` refuses pids
            // that are not processes (0, 1), whatever is found.
            // SAFETY: getpgid only reads.
            let group = i64::from(unsafe { libc::getpgid(pid) });
            if group > 1 && group != i64::from(mine) {
                let _ = signal::kill_group(group, libc::SIGKILL);
            }
            let _ = signal::kill_process(pid, libc::SIGKILL);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
