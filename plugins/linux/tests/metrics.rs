//! The metrics provider over a fixture of the kernel's files.

use manifold_core::engine::Engine;
use manifold_core::protocol::CheckState;
use manifold_core::{Cancel, Item, Provider, Registry};
use manifold_domains::metrics::{self, prop};
use manifold_plugin_linux::{Metrics, Paths};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MEMINFO: &str = "MemTotal:       16000 kB\nMemFree:  100 kB\nMemAvailable:    4000 kB\n";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// `/proc/stat` with `busy` and `idle` ticks.
fn stat(root: &Path, busy: u64, idle: u64) {
    write(
        root,
        "proc/stat",
        &format!("cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\ncpu0 1 0 0 1 0 0 0 0 0 0\n"),
    );
}

fn machine(with_sensor: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    stat(root, 100, 900);
    write(root, "proc/meminfo", MEMINFO);
    if with_sensor {
        write(root, "sys/class/hwmon/hwmon0/name", "nvme\n");
        write(root, "sys/class/hwmon/hwmon0/temp1_input", "99000\n");
        write(root, "sys/class/hwmon/hwmon1/name", "coretemp\n");
        write(root, "sys/class/hwmon/hwmon1/temp1_input", "41000\n");
        write(root, "sys/class/hwmon/hwmon1/temp2_input", "52350\n");
        write(root, "sys/class/hwmon/hwmon1/temp1_label", "Core 0\n");
    }
    dir
}

fn provider(dir: &tempfile::TempDir) -> Arc<Metrics> {
    Arc::new(Metrics::new(Paths::under(dir.path())))
}

/// What the core returns for a query (it rates, so a text filters).
fn ask(m: &Arc<Metrics>, text: &str, domain: Option<&str>) -> Vec<Item> {
    let engine = Engine::new(Registry::new().provider(m.clone()).unwrap());
    let mut items = Vec::new();
    let outcome = engine.query(text, domain, None, &Cancel::new(), &mut |b| items.extend(b));
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    items
}

fn prop_of<'a>(i: &'a Item, name: &str) -> Option<&'a serde_json::Value> {
    i.properties.get(name)
}

fn by_id<'a>(items: &'a [Item], id: &str) -> Option<&'a Item> {
    items.iter().find(|i| i.id == id)
}

#[test]
fn the_four_metrics_say_what_they_are_and_nothing_about_how_to_draw_them() {
    let dir = machine(true);
    let items = ask(&provider(&dir), "", Some("metrics"));
    // A stable listing: by id.
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "metric:cpu.temperature",
            "metric:cpu.use",
            "metric:memory.total",
            "metric:memory.used"
        ]
    );
    for i in &items {
        assert_eq!(i.domain, metrics::DOMAIN);
        assert_eq!(i.kind, metrics::TYPE_METRIC);
        assert!(
            i.subtitle.is_none() && i.icon.is_none() && i.actions.is_empty(),
            "{i:?}"
        );
    }
    let used = by_id(&items, "metric:memory.used").unwrap();
    assert_eq!(prop_of(used, prop::VALUE).unwrap(), 12_000 * 1024);
    assert_eq!(prop_of(used, prop::UNIT).unwrap(), "bytes");
    assert_eq!(prop_of(used, prop::QUANTITY).unwrap(), "memory");
    let total = by_id(&items, "metric:memory.total").unwrap();
    assert_eq!(prop_of(total, prop::VALUE).unwrap(), 16_000 * 1024);
    let temp = by_id(&items, "metric:cpu.temperature").unwrap();
    assert_eq!(
        prop_of(temp, prop::VALUE).unwrap(),
        52.4,
        "the hottest reading of the CPU chip, to 0.1"
    );
    assert_eq!(prop_of(temp, prop::UNIT).unwrap(), "celsius");
    assert_eq!(prop_of(temp, prop::QUANTITY).unwrap(), "temperature");
}

#[test]
fn a_missing_sensor_means_the_item_does_not_exist_and_doctor_says_so() {
    let dir = machine(false);
    let m = provider(&dir);
    let items = ask(&m, "", Some("metrics"));
    assert_eq!(items.len(), 3);
    assert!(m.resolve("metric:cpu.temperature").is_none());
    let checks = m.diagnose();
    let missing: Vec<_> = checks
        .iter()
        .filter(|c| c.state == CheckState::Missing)
        .collect();
    assert_eq!(missing.len(), 1, "{checks:?}");
    assert!(missing[0].name.contains("temperature"));
    // A machine with nothing at all: still no error, just nothing.
    let empty = tempfile::tempdir().unwrap();
    let nothing = Arc::new(Metrics::new(Paths::under(empty.path())));
    assert!(ask(&nothing, "", Some("metrics")).is_empty());
}

#[test]
fn cpu_use_has_no_value_until_there_are_two_readings_and_never_a_made_up_one() {
    let dir = machine(false);
    let m = provider(&dir);
    m.sample();
    let item = m.resolve("metric:cpu.use").unwrap();
    assert!(
        prop_of(&item, prop::VALUE).is_none(),
        "one reading is not a window: {item:?}"
    );
    assert_eq!(prop_of(&item, prop::UNIT).unwrap(), "percent");
    // 300 ticks pass: 100 busy, 200 idle.
    stat(dir.path(), 200, 1100);
    m.sample();
    let item = m.resolve("metric:cpu.use").unwrap();
    assert_eq!(prop_of(&item, prop::VALUE).unwrap(), 33.3);
    // An unscoped search sees the value of a window that exists.
    assert_eq!(
        prop_of(
            by_id(&ask(&m, "cpu", None), "metric:cpu.use").unwrap(),
            prop::VALUE
        )
        .unwrap(),
        33.3
    );
}

#[test]
fn blank_text_with_no_domain_is_the_default_list_and_has_no_metrics_in_it() {
    let dir = machine(true);
    assert!(ask(&provider(&dir), "", None).is_empty());
    assert!(ask(&provider(&dir), "  ", None).is_empty());
    assert_eq!(ask(&provider(&dir), "memory", None).len(), 2);
}

#[test]
fn a_plain_search_never_waits_for_a_window() {
    let dir = machine(false);
    let m = provider(&dir);
    let start = Instant::now();
    let items = ask(&m, "cpu", None);
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "{:?}",
        start.elapsed()
    );
    assert!(prop_of(by_id(&items, "metric:cpu.use").unwrap(), prop::VALUE).is_none());
}

#[test]
fn an_explicit_lookup_and_a_metrics_query_wait_up_to_150_ms_for_a_window() {
    for how in ["resolve", "domain query"] {
        let dir = machine(false);
        let m = provider(&dir);
        let root = dir.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            stat(&root, 200, 1100);
        });
        let start = Instant::now();
        let item = match how {
            "resolve" => m.resolve("metric:cpu.use").unwrap(),
            _ => by_id(&ask(&m, "", Some("metrics")), "metric:cpu.use")
                .unwrap()
                .clone(),
        };
        let took = start.elapsed();
        writer.join().unwrap();
        assert_eq!(prop_of(&item, prop::VALUE).unwrap(), 33.3, "{how}");
        assert!(
            took >= Duration::from_millis(140) && took < Duration::from_millis(400),
            "{how}: {took:?}"
        );
    }
}

#[test]
fn a_lookup_does_not_wait_while_a_sampler_is_running_and_a_stale_value_is_not_shown() {
    let dir = machine(false);
    let m = provider(&dir);
    m.sample();
    let start = Instant::now();
    let item = m.resolve("metric:cpu.use").unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "the sampler's first window is coming"
    );
    assert!(prop_of(&item, prop::VALUE).is_none());
}

#[test]
fn watched_through_the_hub_cpu_use_arrives_without_a_value_and_then_with_one() {
    use manifold_core::engine::Target;
    use manifold_core::watch::{Event, Hub};
    let dir = machine(false);
    let m = provider(&dir);
    let engine = Arc::new(Engine::new(Registry::new().provider(m.clone()).unwrap()));
    let shared = Arc::clone(&engine);
    let hub = Hub::new(move || Arc::clone(&shared));
    hub.attach(&engine);
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = hub
        .watch(
            Target::Items(vec!["metric:cpu.use".into(), "metric:memory.used".into()]),
            Duration::from_millis(100),
            move |e| tx.send(e).is_ok(),
        )
        .unwrap();
    let Event::Update(first) = rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
        panic!()
    };
    let cpu = |u: &manifold_core::watch::Update| {
        u.changed
            .iter()
            .find(|c| c.item.id == "metric:cpu.use")
            .map(|c| c.item.clone())
    };
    assert_eq!(first.seq, 1);
    assert!(
        prop_of(&cpu(&first).unwrap(), prop::VALUE).is_none(),
        "no made-up first number"
    );
    assert_eq!(first.changed.len(), 2, "memory is there at once");
    // The machine does some work; the sampler's next reading completes a window.
    stat(dir.path(), 200, 1100);
    let Event::Update(second) = rx.recv_timeout(Duration::from_secs(3)).unwrap() else {
        panic!()
    };
    assert_eq!(second.changed.len(), 1, "only CPU use changed");
    assert_eq!(prop_of(&cpu(&second).unwrap(), prop::VALUE).unwrap(), 33.3);
    drop(handle);
    let end = Instant::now() + Duration::from_secs(2);
    while hub.threads() > 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hub.threads(), 0, "the sampler ends with its last watch");
}
