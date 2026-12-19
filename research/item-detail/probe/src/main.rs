//! Throwaway measuring code for docs/reviews/item-detail.org. Read-only.
mod util;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
pub static LIVE: AtomicUsize = AtomicUsize::new(0);
struct Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { LIVE.fetch_add(l.size(), Ordering::Relaxed); unsafe { System.alloc(l) } }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { LIVE.fetch_sub(l.size(), Ordering::Relaxed); unsafe { System.dealloc(p, l) } }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 { LIVE.fetch_add(n, Ordering::Relaxed); LIVE.fetch_sub(l.size(), Ordering::Relaxed); unsafe { System.realloc(p, l, n) } }
}
#[global_allocator]
static A: Counting = Counting;
mod lists;
mod stat;
mod mime;
mod apps;
mod rel;
mod commands;
mod metrics;
mod valid;
mod wire;
mod icons;
mod meta;

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "lists" => lists::run(&rest),
        "stat" => stat::run(&rest),
        "mime" => mime::run(&rest),
        "cold" => mime::cold(&rest),
        "apps" => apps::run(&rest),
        "icons" => icons::run(&rest),
        "meta" => meta::run(&rest),
        "metacold" => meta::cold(&rest),
        "wire" => wire::run(&rest),
        "valid" => valid::run(&rest),
        "events" => valid::events(&rest),
        "metrics" => metrics::run(&rest),
        "commands" => commands::run(&rest),
        "rel" => rel::run(&rest),
        "stat2" => stat::run2(&rest),
        _ => eprintln!("unknown command {cmd:?}"),
    }
}
