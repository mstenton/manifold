//! CPU use: the share of time not idle *between two readings*, so it has no
//! value until there are two, and a value is only as good as its window.
//!
//! Who takes the readings: while a watch is open the core calls `sample` on a
//! steady cadence (the sampler). With nobody sampling, an explicit lookup may
//! take a short window of its own (`value(wait = true)`); a plain search never
//! does, and shows no value rather than an old one.

use crate::parse::{self, Times};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a lookup that is allowed to wait takes to make a window.
pub const WAIT: Duration = Duration::from_millis(150);

/// The first gap between samples of a sampler we know nothing about yet.
const FIRST_CADENCE: Duration = Duration::from_millis(250);

pub struct Cpu {
    stat: PathBuf,
    inner: Mutex<Inner>,
}

struct Window {
    value: f64,
    end: Instant,
    len: Duration,
}

struct Inner {
    prev: Option<(Times, Instant)>,
    window: Option<Window>,
    /// When the sampler last took a reading, and the gap before it.
    sampler: Option<(Instant, Duration)>,
}

impl Cpu {
    pub fn new(stat: PathBuf) -> Self {
        Cpu {
            stat,
            inner: Mutex::new(Inner {
                prev: None,
                window: None,
                sampler: None,
            }),
        }
    }

    fn read(&self) -> Option<Times> {
        parse::cpu_times(&std::fs::read_to_string(&self.stat).ok()?)
    }

    /// Whether `/proc/stat` can be read at all (else the metric does not exist).
    pub fn exists(&self) -> bool {
        self.read().is_some()
    }

    /// One reading, taken by the sampler (`from_sampler`) or by a lookup that
    /// makes its own window.
    pub fn sample(&self, from_sampler: bool) {
        let Some(times) = self.read() else { return };
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if from_sampler {
            // A sampler that starts again after a pause must not make a window
            // out of the pause: the first reading of a run of them has none.
            let restart = match inner.sampler {
                None => true,
                Some((at, gap)) => now.duration_since(at) > gap * 3 + Duration::from_secs(1),
            };
            if restart {
                inner.prev = None;
            }
            let gap = inner
                .sampler
                .map_or(FIRST_CADENCE, |(at, _)| now.duration_since(at));
            inner.sampler = Some((now, if restart { FIRST_CADENCE } else { gap }));
        }
        if let Some((before, at)) = inner.prev
            && let Some(value) = parse::busy_percent(before, times)
        {
            inner.window = Some(Window {
                value,
                end: now,
                len: now.duration_since(at),
            });
        }
        inner.prev = Some((times, now));
    }

    /// A window is good for a while after it ended: twice its own length, and
    /// two seconds, which is longer than any sampler's gap that is still going.
    fn fresh(inner: &Inner, now: Instant) -> Option<f64> {
        let w = inner.window.as_ref()?;
        (now.duration_since(w.end) <= w.len * 2 + Duration::from_secs(2)).then_some(w.value)
    }

    fn sampler_running(inner: &Inner, now: Instant) -> bool {
        inner
            .sampler
            .is_some_and(|(at, gap)| now.duration_since(at) <= gap * 2 + Duration::from_secs(2))
    }

    /// The current value, if there is one. With `wait`, and nobody sampling, it
    /// takes a window of its own (up to [`WAIT`]); a sampler that is running has
    /// a first window coming, so nothing waits for it.
    pub fn value(&self, wait: bool) -> Option<f64> {
        let now = Instant::now();
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = Self::fresh(&inner, now) {
                return Some(v);
            }
            if !wait || Self::sampler_running(&inner, now) {
                return None;
            }
        }
        // Our own window: forget any old reading so it is two new ones.
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).prev = None;
        self.sample(false);
        std::thread::sleep(WAIT);
        self.sample(false);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::fresh(&inner, Instant::now())
    }
}
