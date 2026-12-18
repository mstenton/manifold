//! SIGTERM and SIGINT mean "shut down", the same as a client asking for it
//! (what a reinstall does): runs that show output are stopped, plain runs
//! keep going, and the socket is removed.
//!
//! The handler only writes the signal number to a pipe (the one thing that is
//! safe in a handler); a thread reads it and does the work in ordinary code.
//! Handlers, unlike a blocked-signal mask, are reset when a command is
//! started, so nothing the daemon runs inherits any of this.

use std::io::Read;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicI32, Ordering};

static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    let fd = WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        // SAFETY: write(2) is async-signal-safe; the buffer is one byte on the stack.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

/// Start catching SIGTERM and SIGINT. The first one calls `shutdown` on a
/// thread of its own; a second one while that is still going exits at once
/// (for a shutdown that hangs).
pub fn on_termination(shutdown: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a two-element array, as pipe2 requires.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    WRITE_FD.store(fds[1], Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only calls async-signal-safe functions, and the
        // zeroed sigaction is filled in before use.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    // SAFETY: fds[0] is a fresh descriptor that nothing else owns.
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    std::thread::spawn(move || {
        let mut byte = [0u8; 1];
        let mut shutdown = Some(shutdown);
        while reader.read(&mut byte).is_ok_and(|n| n == 1) {
            match shutdown.take() {
                Some(run) => {
                    std::thread::spawn(run);
                }
                None => std::process::exit(130),
            }
        }
    });
    Ok(())
}
