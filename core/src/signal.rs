//! Signalling processes, with one guard for all of it.
//!
//! `kill(2)` treats some pids as something other than a process: `kill(0, s)` is
//! the caller's own process group, `kill(-1, s)` is *every process the user
//! owns* (it ends a login session), and `kill(-0, s)` is `kill(0, s)`. A pid
//! that is wrong by one digit, a zero from a failed parse, or a daemon that
//! claims to be pid 1 must never reach those. Every signal sent to a process
//! or a group in this workspace, code and tests, goes through
//! [`kill_process`] or [`kill_group`], which refuse a pid that is not above 1.
//! A test (`tests/no_raw_kill.rs`) fails if `libc::kill` appears anywhere else.

use std::io;
use std::os::fd::AsRawFd;

/// The pid as the `i32` the OS wants, or an error naming it.
fn checked(pid: i64) -> io::Result<i32> {
    match i32::try_from(pid) {
        Ok(p) if p > 1 => Ok(p),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("pid {pid} is not a process that may be signalled"),
        )),
    }
}

/// Send `signal` to the process `pid`. A pid of 1 or below (or one that does not
/// fit the OS's type) is refused with `InvalidInput` and nothing is sent; any
/// other failure is the OS's (`ESRCH`: no such process).
pub fn kill_process(pid: impl Into<i64>, signal: i32) -> io::Result<()> {
    let pid = checked(pid.into())?;
    // SAFETY: kill(2) with a checked pid above 1 names exactly one process.
    match unsafe { libc::kill(pid, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Send `signal` to the process group led by `pid` (see [`kill_process`] for
/// what is refused).
pub fn kill_group(pid: impl Into<i64>, signal: i32) -> io::Result<()> {
    let pid = checked(pid.into())?;
    // SAFETY: kill(2) with a negated checked pid above 1 names exactly one group.
    match unsafe { libc::kill(-pid, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether the group led by `pid` has any process left. A pid that may not be
/// signalled has no group to ask about, so: no.
pub fn group_exists(pid: impl Into<i64>) -> bool {
    kill_group(pid, 0).is_ok()
}

/// Whether the process `pid` exists (signal 0; a process we may not signal
/// still exists).
pub fn process_exists(pid: impl Into<i64>) -> bool {
    match kill_process(pid, 0) {
        Ok(()) => true,
        Err(e) => e.raw_os_error() == Some(libc::EPERM),
    }
}

/// The pid of the process at the other end of a connected Unix socket, from the
/// *kernel's* record of the connection (`SO_PEERCRED`). It is not what the peer
/// says about itself (a `hello` carries a pid for display only). `None` if the
/// kernel cannot say, or says a pid that may not be signalled.
pub fn peer_pid(socket: &impl AsRawFd) -> Option<i32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for SO_PEERCRED's output.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (rc == 0 && cred.pid > 1).then_some(cred.pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    #[test]
    fn a_pid_that_is_not_a_process_is_refused_and_nothing_is_signalled() {
        for bad in [-1_i64, 0, 1, i64::from(i32::MAX) + 1, i64::MIN] {
            for result in [kill_process(bad, 0), kill_group(bad, 0)] {
                let error = result.expect_err("must be refused");
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad}");
                assert!(error.to_string().contains(&bad.to_string()), "{error}");
            }
            assert!(!group_exists(bad) && !process_exists(bad), "{bad}");
        }
    }

    #[test]
    fn a_real_child_and_its_group_are_signalled() {
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .process_group(0) // its own group, so the group is the child's pid
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(process_exists(pid) && group_exists(pid));
        kill_group(pid, libc::SIGKILL).unwrap();
        child.wait().unwrap();
        let gone = kill_process(pid, libc::SIGTERM).expect_err("reaped");
        assert_eq!(gone.raw_os_error(), Some(libc::ESRCH));
        assert!(!process_exists(pid));
    }

    #[test]
    fn the_peer_is_the_kernels_answer() {
        let (a, b) = UnixStream::pair().unwrap();
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!((peer_pid(&a), peer_pid(&b)), (Some(me), Some(me)));
    }
}
