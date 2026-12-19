use std::time::{Duration, Instant};

pub fn pct(sorted: &[f64], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

/// Run `f` (which does `n` operations) `reps` times; print median and p95 of
/// the whole run and per operation (µs).
pub fn bench<F: FnMut() -> u64>(label: &str, n: usize, reps: usize, mut f: F) -> f64 {
    let mut t = Vec::new();
    let mut sink = 0u64;
    for _ in 0..reps {
        let s = Instant::now();
        sink = sink.wrapping_add(f());
        t.push(s.elapsed().as_secs_f64());
    }
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (med, p95) = (pct(&t, 0.5), pct(&t, 0.95));
    println!(
        "{label:<44} n={n:<7} reps={reps} total med {:>9.2} ms p95 {:>9.2} ms | per item med {:>8.2} us  (first {:.2} ms) [{sink}]",
        med * 1e3,
        p95 * 1e3,
        med / n.max(1) as f64 * 1e6,
        t_first(&t) * 1e3,
    );
    med
}
fn t_first(t: &[f64]) -> f64 { t[0] }

pub fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let s = Instant::now();
    let r = f();
    (r, s.elapsed())
}

pub fn read_list(path: &str) -> Vec<String> {
    std::fs::read_to_string(path).unwrap().lines().map(String::from).collect()
}
