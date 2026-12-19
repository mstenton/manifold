//! What a captured run printed: the last [`KEEP_BYTES`] of its output (stdout
//! and stderr merged, in the order they were written), kept in memory.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// How much output is kept per run. The tail is what matters for a build.
pub const KEEP_BYTES: usize = 256 * 1024;
/// A line longer than this is cut.
pub const MAX_LINE: usize = 4096;
/// The page shows at most this many (the last) lines.
pub const MAX_LINES: usize = 2000;

#[derive(Default)]
pub struct Capture {
    buf: Mutex<Buf>,
    eof: AtomicBool,
    /// Called once when the pipe closes (see [`Capture::when_complete`]).
    on_complete: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct Buf {
    bytes: VecDeque<u8>,
    dropped: u64,
}

/// The kept output, split into lines for a page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lines {
    pub lines: Vec<String>,
    /// Bytes of older output that were dropped to stay within the limit.
    pub dropped_bytes: u64,
    /// Whole lines not shown because the page shows only the last [`MAX_LINES`].
    pub hidden_lines: usize,
}

impl Capture {
    pub fn push(&self, chunk: &[u8]) {
        let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        buf.bytes.extend(chunk);
        let excess = buf.bytes.len().saturating_sub(KEEP_BYTES);
        if excess > 0 {
            buf.bytes.drain(..excess);
            buf.dropped += excess as u64;
        }
    }

    /// Read `source` to its end into this capture, then mark it complete.
    /// The pipe is always drained, so a chatty command never blocks.
    pub fn drain(&self, mut source: impl Read) {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match source.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.push(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        // The hook is taken under its lock after the flag is set, and
        // `when_complete` checks the flag under the same lock: one of the two
        // sees the other, so the hook runs exactly once.
        let hook = {
            let mut slot = self.on_complete.lock().unwrap_or_else(|e| e.into_inner());
            self.eof.store(true, Ordering::SeqCst);
            slot.take()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Run `hook` when the pipe closes: now, if it already has.
    pub fn when_complete(&self, hook: impl FnOnce() + Send + 'static) {
        let mut slot = self.on_complete.lock().unwrap_or_else(|e| e.into_inner());
        if self.eof.load(Ordering::SeqCst) {
            drop(slot);
            hook();
        } else {
            *slot = Some(Box::new(hook));
        }
    }

    /// Every writer has closed the pipe: nothing more will arrive.
    pub fn is_complete(&self) -> bool {
        self.eof.load(Ordering::SeqCst)
    }

    pub fn lines(&self) -> Lines {
        let buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        let bytes: Vec<u8> = buf.bytes.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if lines.last() == Some(&"") {
            lines.pop(); // the final newline ends a line, it does not start one
        }
        if buf.dropped > 0 && !lines.is_empty() {
            lines.remove(0); // the first line is a fragment of a dropped one
        }
        let hidden = lines.len().saturating_sub(MAX_LINES);
        let lines = lines[hidden..]
            .iter()
            .map(|l| cut(l.trim_end_matches('\r')))
            .collect();
        Lines {
            lines,
            dropped_bytes: buf.dropped,
            hidden_lines: hidden,
        }
    }
}

fn cut(line: &str) -> String {
    if line.len() <= MAX_LINE {
        return line.to_string();
    }
    let mut end = MAX_LINE;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_come_back_in_order_with_the_final_newline_not_a_blank_line() {
        let c = Capture::default();
        c.push(b"one\ntwo\r\n\nfour\n");
        assert_eq!(c.lines().lines, ["one", "two", "", "four"]);
        let c = Capture::default();
        c.push(b"no newline");
        assert_eq!(c.lines().lines, ["no newline"]);
        assert!(Capture::default().lines().lines.is_empty());
    }

    #[test]
    fn only_the_tail_is_kept_and_the_dropped_amount_is_counted() {
        let c = Capture::default();
        let line = "x".repeat(99) + "\n"; // 100 bytes
        for n in 0..(KEEP_BYTES / 100 + 500) {
            c.push(format!("{n:05} {line}").as_bytes());
        }
        let kept = c.lines();
        assert!(kept.dropped_bytes > 0);
        assert!(kept.lines.len() <= MAX_LINES);
        // The newest line is there; the oldest is not; no fragment leads.
        let last = KEEP_BYTES / 100 + 499;
        assert!(
            kept.lines
                .last()
                .unwrap()
                .starts_with(&format!("{last:05} "))
        );
        assert!(kept.lines.iter().all(|l| l.len() == 105));
        assert!(!kept.lines.iter().any(|l| l.starts_with("00000 ")));
    }

    #[test]
    fn the_page_shows_the_last_lines_and_says_how_many_it_hid() {
        let c = Capture::default();
        for n in 0..(MAX_LINES + 30) {
            c.push(format!("{n}\n").as_bytes());
        }
        let l = c.lines();
        assert_eq!((l.lines.len(), l.hidden_lines), (MAX_LINES, 30));
        assert_eq!(l.lines[0], "30");
    }

    #[test]
    fn a_long_line_is_cut_on_a_character_boundary_and_bad_utf8_survives() {
        let c = Capture::default();
        c.push("é".repeat(MAX_LINE).as_bytes());
        c.push(b"\nok\xff\n");
        let l = c.lines().lines;
        assert!(l[0].ends_with('…') && l[0].len() <= MAX_LINE + 3);
        assert_eq!(l[1], "ok\u{fffd}");
    }

    #[test]
    fn draining_reads_to_the_end_and_marks_the_capture_complete() {
        let c = Capture::default();
        assert!(!c.is_complete());
        c.drain(&b"a\nb\n"[..]);
        assert!(c.is_complete());
        assert_eq!(c.lines().lines, ["a", "b"]);
    }
}
