//! `manifold watch`: keep a question open and print what changes.
//!
//! One connection, one watch. The loop waits (with `poll`) on three things at
//! once: the daemon's socket, a pipe that SIGINT and SIGTERM write to, and our
//! own stdout, so a quiet watch whose reader has gone (`| head -1`) ends too,
//! not only at the next write. It ends cleanly (status 0) on Ctrl-C and on a
//! closed stdout, and the daemon, seeing the connection close, drops the watch.
//!
//! A daemon that goes away (a restart, a reinstall) or goes silent (the daemon
//! sends `alive` every 2 s, so a long silence is a hung daemon, not a steady
//! value) is *lost*: we say so, reconnect with backoff (the first connect
//! starts a daemon as any command does), watch again, and say so. What the
//! consumer saw before is reconciled against the new baseline, so an item that
//! went away while we were disconnected is reported `removed`.

use crate::connect;
use manifold_core::protocol::{Changed, Response, WatchQuery};
use manifold_core::{Client, Item, Order, Watch};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// How long without a heartbeat counts as lost, unless `--silence` says.
pub const DEFAULT_SILENCE: Duration = Duration::from_secs(10);
/// The shortest `--silence`: the daemon's heartbeat is every 2 s.
const MIN_SILENCE: Duration = Duration::from_secs(3);
const BACKOFF_START: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(5);

pub struct Args {
    pub ids: Vec<String>,
    /// `Some` means a query watch (the words may be none).
    pub query: Option<Vec<String>>,
    pub domain: Option<String>,
    pub scope: Option<String>,
    pub relation: Option<String>,
    pub literal: bool,
    pub order: Order,
    pub interval: Option<String>,
    pub silence: Option<String>,
    /// One id, and its detail as it is read.
    pub detail: bool,
}

/// `500ms`, `1s`, `2m`, `1h`: a whole number and a unit.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| format!("'{text}' needs a unit: ms, s, m or h (for example 500ms or 1s)"))?;
    let (number, unit) = text.split_at(split);
    let n: u64 = number
        .parse()
        .map_err(|_| format!("'{text}' is not a duration (for example 500ms or 1s)"))?;
    let ms = match unit {
        "ms" => n,
        "s" => n.saturating_mul(1000),
        "m" => n.saturating_mul(60_000),
        "h" => n.saturating_mul(3_600_000),
        _ => return Err(format!("'{text}': the unit is ms, s, m or h")),
    };
    Ok(Duration::from_millis(ms))
}

// ---- signals: a pipe a handler writes to, so the loop can poll for it --------

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let fd = SIGNAL_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: write(2) is async-signal-safe; the buffer is one byte.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

/// The read end of the pipe SIGINT and SIGTERM write to.
fn catch_signals() -> Result<i32, String> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: a two-element array, as pipe2 requires.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!(
            "cannot catch signals: {}",
            std::io::Error::last_os_error()
        ));
    }
    SIGNAL_FD.store(fds[1], Ordering::Relaxed);
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only calls write(2); the sigaction is filled in.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(format!(
                    "cannot catch signals: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(fds[0])
}

/// What ended a wait.
#[derive(PartialEq)]
enum Woke {
    Ready,
    Quit,
    Timeout,
}

fn poll(socket: Option<i32>, signal_fd: i32, wait: Duration) -> Woke {
    let mut fds = [
        libc::pollfd {
            fd: socket.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: signal_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        // Nothing to ask of stdout: a reader that left shows as an error.
        libc::pollfd {
            fd: 1,
            events: 0,
            revents: 0,
        },
    ];
    let ms = wait.as_millis().min(i32::MAX as u128) as libc::c_int;
    loop {
        // SAFETY: `fds` is a three-element array of initialised pollfds.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 3, ms) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Woke::Quit;
        }
        if fds[1].revents != 0
            || fds[2].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
        {
            return Woke::Quit;
        }
        return if n == 0 { Woke::Timeout } else { Woke::Ready };
    }
}

// ---- output ------------------------------------------------------------------

/// stdout was closed by whoever reads it.
struct Closed;

struct Out {
    json: bool,
    /// Ids the consumer has been told are there.
    shown: BTreeSet<String>,
    /// Ids it has been told are absent.
    absent: BTreeSet<String>,
    partial: bool,
}

impl Out {
    fn line(&self, plain: String, json: Value) -> Result<(), Closed> {
        let text = if self.json { json.to_string() } else { plain };
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{text}")
            .and_then(|()| stdout.flush())
            .map_err(|_| Closed)
    }

    fn changed(&mut self, seq: u64, c: &Changed) -> Result<(), Closed> {
        self.shown.insert(c.item.id.clone());
        self.absent.remove(&c.item.id);
        let mut event = json!({"event": "changed", "seq": seq, "id": c.item.id, "item": c.item});
        if let Some(rank) = &c.rank {
            event["rank"] = json!(rank);
        }
        self.line(
            format!("changed  {}  {}", c.item.id, describe(&c.item)),
            event,
        )
    }

    fn removed(&mut self, seq: u64, id: &str) -> Result<(), Closed> {
        // Said once: not again for an id already reported absent.
        let was_shown = self.shown.remove(id);
        let newly_absent = self.absent.insert(id.to_string());
        if !was_shown && !newly_absent {
            return Ok(());
        }
        self.line(
            format!("removed  {id}"),
            json!({"event": "removed", "seq": seq, "id": id}),
        )
    }

    /// A line about the connection, not about an item: a JSON event on stdout
    /// for a program, a line on stderr for a person (stdout stays items only).
    fn event(&self, name: &str, plain: &str, reason: Option<&str>) -> Result<(), Closed> {
        if self.json {
            let mut event = json!({"event": name});
            if let Some(reason) = reason {
                event["reason"] = json!(reason);
            }
            self.line(String::new(), event)
        } else {
            eprintln!("{plain}");
            Ok(())
        }
    }
}

/// The words after the id: the label, its detail, and its value if it has one.
pub fn describe(item: &Item) -> String {
    use manifold_domains::commands::{shown_label, shown_note, unix_now};
    let now = unix_now();
    let mut text = shown_label(item, now);
    // A run's clock text replaces its subtitle (the daemon sends the time, not
    // the words), as in rofi.
    let note = shown_note(item, now);
    if let Some(detail) = note
        .as_deref()
        .or(item.subtitle.as_deref())
        .filter(|d| !d.is_empty())
    {
        text.push_str(&format!("  ({detail})"));
    }
    if let Some(value) = item.properties.get("value") {
        let number = match value.as_f64() {
            Some(x) if x.fract() == 0.0 && x.abs() < 1e15 => format!("{}", x as i64),
            Some(x) => format!("{x}"),
            None => value.to_string(),
        };
        let unit = item
            .properties
            .get("unit")
            .and_then(Value::as_str)
            .unwrap_or("");
        text.push_str(format!("  {number} {unit}").trim_end());
    }
    text
}

// ---- the loop ----------------------------------------------------------------

enum Ended {
    /// Ctrl-C, or stdout went away.
    Quit,
    /// The connection was lost; the reason is for a person.
    Lost(String),
    /// The daemon ended the watch (its question can no longer be asked).
    Failed(String),
}

pub fn run(args: Args, json: bool) -> Result<(), String> {
    let (what, interval_ms, silence) = plan(&args)?;
    // Printing to a closed pipe is an error to handle, not a death by signal:
    // we want to say goodbye to the daemon first.
    // SAFETY: setting a signal's disposition touches no Rust state.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let signal_fd = catch_signals()?;
    let mut out = Out {
        json,
        shown: BTreeSet::new(),
        absent: BTreeSet::new(),
        partial: false,
    };
    let mut backoff = BACKOFF_START;
    let mut first = true;
    loop {
        let connected = connect::connect().and_then(|mut client| {
            client.set_silence(silence).map_err(|e| e.to_string())?;
            match client.watch(1, what.clone(), interval_ms) {
                Ok(_) => Ok(client),
                // The daemon understood and said no: retrying cannot help.
                Err(e) if e.kind() == std::io::ErrorKind::Other => Err(format!("\u{0}{e}")),
                Err(e) => Err(e.to_string()),
            }
        });
        let ended = match connected {
            Ok(mut client) => {
                if !first
                    && out
                        .event("reconnected", "manifold: reconnected", None)
                        .is_err()
                {
                    return Ok(());
                }
                let was_first = first;
                first = false;
                backoff = BACKOFF_START;
                let ended = pump(&mut client, &mut out, signal_fd, silence, !was_first);
                // Best effort: the daemon would see the connection close anyway.
                if matches!(ended, Ended::Quit) {
                    let _ = client.set_silence(Duration::from_millis(500));
                    let _ = client.unwatch(1);
                }
                ended
            }
            Err(message) if message.starts_with('\u{0}') => {
                return Err(message.trim_start_matches('\u{0}').to_string());
            }
            Err(message) if first => return Err(message),
            Err(message) => Ended::Lost(message),
        };
        match ended {
            Ended::Quit => return Ok(()),
            Ended::Failed(message) => {
                if json {
                    println!("{}", json!({"event": "error", "message": message}));
                    return Err(String::new());
                }
                return Err(message);
            }
            Ended::Lost(reason) => {
                let plain = format!("manifold: connection lost ({reason}), reconnecting");
                if out.event("disconnected", &plain, Some(&reason)).is_err() {
                    return Ok(());
                }
                if poll(None, signal_fd, backoff) == Woke::Quit {
                    return Ok(());
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

/// Read messages until something ends the watch.
fn pump(
    client: &mut Client,
    out: &mut Out,
    signal_fd: i32,
    silence: Duration,
    reconnected: bool,
) -> Ended {
    let socket = client.as_raw_fd();
    let mut baseline_pending = reconnected;
    loop {
        if !client.buffered() {
            match poll(Some(socket), signal_fd, silence) {
                Woke::Quit => return Ended::Quit,
                Woke::Timeout => {
                    return Ended::Lost(format!("nothing heard for {} s", silence.as_secs()));
                }
                Woke::Ready => {}
            }
        }
        let response = match client.recv() {
            Ok(r) => r,
            Err(e) => return Ended::Lost(e.to_string()),
        };
        match response {
            Response::Update {
                seq,
                changed,
                removed,
                order,
                partial,
                ..
            } => {
                let printed = (|| {
                    let mut told = Vec::new();
                    for c in &changed {
                        told.push(c.item.id.clone());
                        out.changed(seq, c)?;
                    }
                    for id in &removed {
                        out.removed(seq, id)?;
                    }
                    if std::mem::take(&mut baseline_pending) {
                        // After a reconnect: what we showed before and the new
                        // daemon does not have is gone.
                        let gone: Vec<String> = out
                            .shown
                            .iter()
                            .filter(|id| !told.contains(id))
                            .cloned()
                            .collect();
                        for id in gone {
                            out.removed(seq, &id)?;
                        }
                    }
                    if let Some(order) = order {
                        out.line(
                            format!("order    {}", order.join(", ")),
                            json!({"event": "order", "seq": seq, "ids": order}),
                        )?;
                    }
                    if partial != out.partial {
                        out.partial = partial;
                        out.line(
                            format!("partial  {partial}"),
                            json!({"event": "partial", "seq": seq, "partial": partial}),
                        )?;
                    }
                    Ok::<(), Closed>(())
                })();
                if printed.is_err() {
                    return Ended::Quit;
                }
            }
            Response::Error {
                watch: Some(_),
                message,
                ..
            } => return Ended::Failed(message),
            _ => {}
        }
    }
}

/// What to watch, how often, and how long a silence to put up with.
fn plan(args: &Args) -> Result<(Watch, Option<u64>, Duration), String> {
    let what = if !args.ids.is_empty() {
        if args.query.is_some() || args.domain.is_some() || args.scope.is_some() {
            return Err(
                "watch ids, or watch a query (--query, --domain, --scope), not both".into(),
            );
        }
        if args.detail {
            let [id] = args.ids.as_slice() else {
                return Err("--detail is for one item".into());
            };
            Watch::Detail(id.clone())
        } else {
            Watch::Items(args.ids.clone())
        }
    } else if args.query.is_some() || args.domain.is_some() || args.scope.is_some() {
        Watch::Query(WatchQuery {
            text: args.query.clone().unwrap_or_default().join(" "),
            domain: args.domain.clone(),
            scope: args.scope.clone(),
            relation: args.relation.clone(),
            order: args.order,
            literal: args.literal,
        })
    } else {
        return Err("say what to watch: item ids, or --query WORDS (or --domain D)".into());
    };
    let interval = args
        .interval
        .as_deref()
        .map(parse_duration)
        .transpose()?
        .map(|d| d.as_millis() as u64);
    let silence = match args.silence.as_deref() {
        Some(text) => parse_duration(text)?,
        None => DEFAULT_SILENCE,
    };
    if silence < MIN_SILENCE {
        return Err(format!(
            "--silence must be at least {} s: the daemon says it is alive every 2 s",
            MIN_SILENCE.as_secs()
        ));
    }
    Ok((what, interval, silence))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_a_number_and_a_unit() {
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("1s"), Ok(Duration::from_secs(1)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Ok(Duration::from_secs(3600)));
        assert!(parse_duration("5").unwrap_err().contains("unit"));
        assert!(parse_duration("fast").is_err());
        assert!(parse_duration("1.5s").is_err());
        assert!(parse_duration("3d").unwrap_err().contains("ms, s, m or h"));
    }

    #[test]
    fn a_value_is_written_with_its_unit_and_without_a_needless_decimal() {
        let mut item = Item::new("metric:x", "metrics", "metric", "Thing");
        item.properties.insert("value".into(), 12.5.into());
        item.properties.insert("unit".into(), "percent".into());
        assert_eq!(describe(&item), "Thing  12.5 percent");
        item.properties.insert("value".into(), 4096.into());
        item.properties.insert("unit".into(), "bytes".into());
        assert_eq!(describe(&item), "Thing  4096 bytes");
        item.properties.remove("value");
        item.subtitle = Some("running".into());
        assert_eq!(describe(&item), "Thing  (running)");
    }

    #[test]
    fn a_running_run_and_a_remembered_command_are_told_from_the_clock_not_the_daemons_words() {
        use manifold_domains::commands::{DOMAIN, TYPE_COMMAND, TYPE_INVOCATION, unix_now};
        let now = unix_now();
        let mut run = Item::new("command:1", DOMAIN, TYPE_INVOCATION, "sleep 60");
        run.subtitle = Some("running".into());
        run.properties.insert("state".into(), "running".into());
        run.properties.insert("started".into(), (now - 12).into());
        let text = describe(&run);
        assert!(
            text == "sleep 60  (running for 12 s)" || text == "sleep 60  (running for 13 s)",
            "{text}"
        );
        let mut command = Item::new("command:x", DOMAIN, TYPE_COMMAND, "ls");
        command.subtitle = Some("ls -l".into());
        command.properties.insert("last".into(), (now - 180).into());
        assert_eq!(describe(&command), "ls  (run 3 min ago)");
        // An ended run keeps its own words.
        run.properties.insert("state".into(), "exited".into());
        run.subtitle = Some("exited (0) after 3 s".into());
        assert_eq!(describe(&run), "sleep 60  (exited (0) after 3 s)");
    }
}
