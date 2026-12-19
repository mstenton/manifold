//! Reading the kernel's text formats. Pure functions, so they are tested on
//! fixed strings.

/// The CPU's time counters (all cores together), in ticks: how much was spent
/// and how much of that was idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    pub total: u64,
    pub idle: u64,
}

/// The aggregate `cpu` line of `/proc/stat`: user nice system idle iowait irq
/// softirq steal (guest time is already inside user, so it is not added twice).
pub fn cpu_times(stat: &str) -> Option<Times> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let n: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|f| f.parse().ok())
        .collect::<Option<_>>()?;
    if n.len() < 4 {
        return None;
    }
    Some(Times {
        total: n.iter().sum(),
        idle: n[3] + n.get(4).copied().unwrap_or(0),
    })
}

/// The share of time that was not idle between two readings, in percent to
/// 0.1. `None` when no time passed.
pub fn busy_percent(before: Times, after: Times) -> Option<f64> {
    let total = after.total.checked_sub(before.total).filter(|t| *t > 0)?;
    let idle = after.idle.saturating_sub(before.idle).min(total);
    Some((((total - idle) as f64 * 1000.0) / total as f64).round() / 10.0)
}

/// `(total, available)` in bytes from `/proc/meminfo` (which counts in kB).
pub fn memory(meminfo: &str) -> Option<(u64, u64)> {
    let field = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find(|l| l.starts_with(name))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        kb.checked_mul(1024)
    };
    let total = field("MemTotal:")?;
    Some((total, field("MemAvailable:")?.min(total)))
}

/// A hwmon temperature file's millidegrees as degrees Celsius to 0.1.
pub fn celsius(milli: &str) -> Option<f64> {
    let m: i64 = milli.trim().parse().ok()?;
    Some((m as f64 / 100.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 0 50 800 40 5 5 0 0 0\ncpu0 50 0 25 400 20 2 3 0 0 0\nintr 1\n";

    #[test]
    fn the_aggregate_line_is_read_not_a_core() {
        let t = cpu_times(STAT).unwrap();
        assert_eq!(t.total, 1000);
        assert_eq!(t.idle, 840, "idle and iowait count as idle");
    }

    #[test]
    fn busy_percent_is_the_non_idle_share_of_the_difference() {
        let a = Times {
            total: 1000,
            idle: 840,
        };
        let b = Times {
            total: 2000,
            idle: 1590,
        };
        assert_eq!(busy_percent(a, b), Some(25.0));
        assert_eq!(busy_percent(a, a), None, "no time passed: no value");
        let c = Times {
            total: 1003,
            idle: 841,
        };
        assert_eq!(busy_percent(a, c), Some(66.7));
    }

    #[test]
    fn a_garbled_stat_gives_nothing() {
        assert_eq!(cpu_times(""), None);
        assert_eq!(cpu_times("cpu  1 2\n"), None);
        assert_eq!(cpu_times("cpu  a b c d\n"), None);
    }

    #[test]
    fn memory_is_in_bytes_and_available_never_exceeds_total() {
        let m = "MemTotal:       16000 kB\nMemFree: 1 kB\nMemAvailable:    4000 kB\n";
        assert_eq!(memory(m), Some((16_384_000, 4_096_000)));
        assert_eq!(memory("MemTotal: 5 kB\n"), None, "no MemAvailable");
        assert_eq!(
            memory("MemTotal: 1 kB\nMemAvailable: 9 kB\n"),
            Some((1024, 1024))
        );
    }

    #[test]
    fn temperature_is_rounded_to_a_tenth() {
        assert_eq!(celsius("45000\n"), Some(45.0));
        assert_eq!(celsius("45349"), Some(45.3));
        assert_eq!(celsius("45350"), Some(45.4));
        assert_eq!(celsius("hot"), None);
    }
}
