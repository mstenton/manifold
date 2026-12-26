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

/// What `/proc/<pid>/stat` says about one process.
struct Stat {
    zombie: bool,
    pgrp: i64,
    /// When it started, in clock ticks since boot (field 22): the same kind of
    /// number for every process, so two can be compared with no wall clock.
    start_ticks: u64,
}

fn stat_of(pid: i64) -> Option<Stat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold spaces and parentheses:
    // everything after the *last* `)` is plain fields, starting at field 3.
    let rest = text.get(text.rfind(')')? + 1..)?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?; // 3
    let _ppid = fields.next()?; // 4
    let pgrp = fields.next()?.parse().ok()?; // 5
    let start_ticks = fields.nth(22 - 6)?.parse().ok()?; // 22
    Some(Stat {
        zombie: state == "Z" || state == "X",
        pgrp,
        start_ticks,
    })
}

/// When the process `pid` started, in clock ticks since boot, or `None` if
/// there is no such process (or `/proc` cannot say). Record it when a run's
/// leader is spawned and pass it to [`kill_group_of`] later.
pub fn start_ticks(pid: impl Into<i64>) -> Option<u64> {
    stat_of(pid.into()).map(|s| s.start_ticks)
}

/// Whether a live process belongs to the group `pgid`, which was led by a
/// process that started at `leader_started` ticks (see [`start_ticks`]).
///
/// A group's id is not reused while the group has members, but once it is
/// empty the number can become some unrelated process, which may lead a group
/// of its own: signalling `-pgid` would hit a stranger. So a member counts
/// only if it could have belonged to *this* group: the leader itself (same
/// start time) or a descendant (started no earlier than the leader). A
/// process that merely has the same number, started some other time, is not.
pub fn group_has_member(pgid: impl Into<i64>, leader_started: u64) -> bool {
    let pgid = pgid.into();
    if checked(pgid).is_err() {
        return false;
    }
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i64>().ok())
        .filter_map(|pid| Some((pid, stat_of(pid)?)))
        .any(|(pid, stat)| {
            stat.pgrp == pgid
                && !stat.zombie
                && if pid == pgid {
                    stat.start_ticks == leader_started
                } else {
                    stat.start_ticks >= leader_started
                }
        })
}

/// [`kill_group`], but only if [`group_has_member`] says the group is still
/// the one a run's leader started. With no member left it sends nothing and
/// fails with `ESRCH`, as a group that is gone does.
pub fn kill_group_of(pgid: impl Into<i64>, leader_started: u64, signal: i32) -> io::Result<()> {
    let pgid = pgid.into();
    if !group_has_member(pgid, leader_started) {
        // A pid that may not be signalled is still refused as such.
        checked(pgid)?;
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    kill_group(pgid, signal)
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

    /// A child that leads its own group, started like a run's leader.
    fn leader(script: &str) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    #[test]
    fn a_group_with_a_live_member_is_found_and_signalled() {
        let mut child = leader("sleep 30");
        let pid = child.id();
        let started = start_ticks(pid).expect("a live process has a start time");
        assert!(group_has_member(pid, started));
        kill_group_of(pid, started, libc::SIGKILL).unwrap();
        child.wait().unwrap();
        assert!(!group_has_member(pid, started), "reaped and gone");
        let gone = kill_group_of(pid, started, libc::SIGTERM).expect_err("nothing to signal");
        assert_eq!(gone.raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn a_process_that_only_has_the_same_number_is_not_the_group() {
        // The number of a live leader, with a start time that is not its own:
        // as if the old leader were gone and this process had taken its pid.
        let mut stranger = leader("sleep 30");
        let pid = stranger.id();
        let real = start_ticks(pid).unwrap();
        assert!(!group_has_member(pid, real + 1_000));
        let refused = kill_group_of(pid, real + 1_000, libc::SIGKILL).expect_err("not ours");
        assert_eq!(refused.raw_os_error(), Some(libc::ESRCH));
        // And it was left alone.
        assert!(stranger.try_wait().unwrap().is_none(), "it was signalled");
        assert!(process_exists(pid));
        kill_group(pid, libc::SIGKILL).unwrap();
        stranger.wait().unwrap();
    }

    #[test]
    fn a_descendant_keeps_the_group_alive_after_its_leader_is_reaped() {
        // The leader leaves; what it started stays in the group.
        let mut child = leader("sleep 30 & exit 0");
        let pid = child.id();
        let started = start_ticks(pid).unwrap();
        child.wait().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !group_has_member(pid, started) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(group_has_member(pid, started), "the sleep is still there");
        kill_group_of(pid, started, libc::SIGKILL).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while group_has_member(pid, started) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!group_has_member(pid, started));
    }

    #[test]
    fn pids_that_are_not_processes_have_no_group() {
        for bad in [-1_i64, 0, 1] {
            assert!(!group_has_member(bad, 0), "{bad}");
            let error = kill_group_of(bad, 0, 0).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
        assert!(start_ticks(2_000_000_000_i64).is_none());
    }

    #[test]
    fn the_peer_is_the_kernels_answer() {
        let (a, b) = UnixStream::pair().unwrap();
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!((peer_pid(&a), peer_pid(&b)), (Some(me), Some(me)));
    }
}
