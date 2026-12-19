//! The CPU temperature sensor, if the kernel has one.

use crate::parse;
use std::path::Path;

/// The `name` of a hwmon chip that is a CPU's own sensor.
const CPU_CHIPS: [&str; 4] = ["coretemp", "k10temp", "zenpower", "cpu_thermal"];

/// The chip that reports the CPU's temperature, and its hottest reading in
/// degrees Celsius. `None` when there is no such chip or no readable reading
/// (a virtual machine, a container): the metric then does not exist.
pub fn cpu_temperature(hwmon: &Path) -> Option<(String, f64)> {
    let mut chips: Vec<_> = std::fs::read_dir(hwmon).ok()?.flatten().collect();
    chips.sort_by_key(|c| c.file_name());
    for chip in chips {
        let dir = chip.path();
        let Ok(name) = std::fs::read_to_string(dir.join("name")) else {
            continue;
        };
        let name = name.trim();
        if !CPU_CHIPS.contains(&name) {
            continue;
        }
        let hottest = std::fs::read_dir(&dir)
            .ok()?
            .flatten()
            .filter(|f| {
                let n = f.file_name();
                let n = n.to_string_lossy();
                n.starts_with("temp") && n.ends_with("_input")
            })
            .filter_map(|f| std::fs::read_to_string(f.path()).ok())
            .filter_map(|text| parse::celsius(&text))
            .fold(None, |best: Option<f64>, t| {
                Some(best.map_or(t, |b| b.max(t)))
            });
        if let Some(t) = hottest {
            return Some((name.to_string(), t));
        }
    }
    None
}
