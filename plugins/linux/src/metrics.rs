//! The provider of the `metrics` domain.

use crate::cpu::Cpu;
use crate::{parse, sensors};
use manifold_core::protocol::Check;
use manifold_core::{Cancel, Candidate, Item, Live, Provider, Query, Sink, Watching};
use manifold_domains::metrics::{DOMAIN, metric, quantity, unit};
use serde_json::{Number, Value};
use std::path::{Path, PathBuf};

/// The shortest time between two readings.
pub const SAMPLE_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
pub const CPU_USE: &str = "metric:cpu.use";
pub const MEMORY_USED: &str = "metric:memory.used";
pub const MEMORY_TOTAL: &str = "metric:memory.total";
pub const CPU_TEMPERATURE: &str = "metric:cpu.temperature";

/// Where the kernel's files are. Tests point it at a fixture tree.
#[derive(Debug, Clone)]
pub struct Paths {
    pub stat: PathBuf,
    pub meminfo: PathBuf,
    pub hwmon: PathBuf,
}

impl Paths {
    /// The machine's own.
    pub fn system() -> Self {
        Paths::under(Path::new("/"))
    }

    /// The same layout below `root`.
    pub fn under(root: &Path) -> Self {
        Paths {
            stat: root.join("proc/stat"),
            meminfo: root.join("proc/meminfo"),
            hwmon: root.join("sys/class/hwmon"),
        }
    }
}

pub struct Metrics {
    paths: Paths,
    cpu: Cpu,
}

fn number(x: f64) -> Option<Value> {
    Number::from_f64(x).map(Value::Number)
}

impl Metrics {
    pub fn new(paths: Paths) -> Self {
        Metrics {
            cpu: Cpu::new(paths.stat.clone()),
            paths,
        }
    }

    /// Take one reading for CPU use: what the core's sampler calls, once per
    /// period however many watches there are.
    pub fn sample(&self) {
        self.cpu.sample(true);
    }

    fn memory(&self) -> Option<(u64, u64)> {
        parse::memory(&std::fs::read_to_string(&self.paths.meminfo).ok()?)
    }

    fn item(&self, id: &str, wait: bool) -> Option<Item> {
        match id {
            CPU_USE => self.cpu.exists().then(|| {
                metric(
                    CPU_USE,
                    "CPU use",
                    unit::PERCENT,
                    quantity::UTILISATION,
                    self.cpu.value(wait).and_then(number),
                )
            }),
            MEMORY_USED => self.memory().map(|(total, available)| {
                metric(
                    MEMORY_USED,
                    "Memory used",
                    unit::BYTES,
                    quantity::MEMORY,
                    Some((total - available).into()),
                )
            }),
            MEMORY_TOTAL => self.memory().map(|(total, _)| {
                metric(
                    MEMORY_TOTAL,
                    "Memory total",
                    unit::BYTES,
                    quantity::MEMORY,
                    Some(total.into()),
                )
            }),
            CPU_TEMPERATURE => sensors::cpu_temperature(&self.paths.hwmon).map(|(_, celsius)| {
                metric(
                    CPU_TEMPERATURE,
                    "CPU temperature",
                    unit::CELSIUS,
                    quantity::TEMPERATURE,
                    number(celsius),
                )
            }),
            _ => None,
        }
    }

    const IDS: [&'static str; 4] = [CPU_USE, MEMORY_USED, MEMORY_TOTAL, CPU_TEMPERATURE];
}

impl Provider for Metrics {
    fn name(&self) -> &str {
        "linux"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == DOMAIN
    }

    /// Every metric that exists, for any text but none (the core rates them). A query
    /// scoped to the domain may wait briefly for a CPU window; a plain search
    /// never does. Metrics are not inside anything, so a scope gets nothing.
    fn query(&self, query: &Query, _: &Cancel, sink: &mut Sink) {
        if query.scope.is_some() {
            return;
        }
        // Blank text asks for a default list, and that is not where numbers
        // about the machine belong: name one, or ask for the domain.
        if query.domain.is_none() && query.text.trim().is_empty() {
            return;
        }
        let wait = query.domain.as_deref() == Some(DOMAIN);
        sink.offer(
            Self::IDS
                .iter()
                .filter_map(|id| self.item(id, wait))
                .map(Candidate::new)
                .collect(),
        );
    }

    /// An explicit lookup may wait for a CPU window (see [`Cpu::value`]).
    fn resolve(&self, id: &str) -> Option<Item> {
        self.item(id, true)
    }

    /// Everything here is a reading of the machine now, so it is sampled at
    /// the pace of the fastest watcher, no faster than every 250 ms.
    fn live(&self, what: Watching<'_>) -> Live {
        let ours = match what {
            Watching::Item(id) => Self::IDS.contains(&id),
            Watching::Query(q) => {
                q.scope.is_none()
                    && (q.domain.as_deref() == Some(DOMAIN)
                        || q.domain.is_none() && !q.text.trim().is_empty())
            }
        };
        if ours {
            Live::Sampled {
                every: SAMPLE_EVERY,
            }
        } else {
            Live::Static
        }
    }

    fn sample(&self) {
        Metrics::sample(self);
    }

    fn claimed_ids(&self) -> Vec<String> {
        Self::IDS.iter().map(|s| s.to_string()).collect()
    }

    fn diagnose(&self) -> Vec<Check> {
        let mut have = Vec::new();
        let mut missing = Vec::new();
        for (id, name) in [
            (CPU_USE, "cpu use"),
            (MEMORY_USED, "memory"),
            (CPU_TEMPERATURE, "cpu temperature"),
        ] {
            if self.item(id, false).is_some() {
                have.push(name);
            } else {
                missing.push(name);
            }
        }
        let mut checks = vec![Check::ok(
            "linux",
            if have.is_empty() {
                "no readings available".to_string()
            } else {
                format!("metrics: {}", have.join(", "))
            },
        )];
        for name in missing {
            checks.push(Check::missing(
                format!("linux {name}"),
                "not available on this machine (no such kernel interface or sensor)",
                format!("the {name} metric does not exist"),
            ));
        }
        checks
    }
}
