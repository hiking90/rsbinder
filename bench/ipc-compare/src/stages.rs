//! `b3 --stages yes` (`--impl rsb-topic-loan|ix`): where a publish-subscribe item's time goes.
//! Each side records named spans and reports their median to stderr, with the process's CPU
//! time, page faults and huge page mappings over the run, and the publisher how recently it
//! last wrote each place it writes. The publisher writes the time it finished its copy after
//! the stamp, so the subscriber can part what came before the publish from what came after.
//! `places` is the publisher's copy alone, in one process.
//!
//! Recording moves the 4 MiB rows copied out where the publisher outruns the subscriber (a
//! vouched subscriber: 1800 to 2600 msg/s without it, 3200 to 3600 with it); quote those rows
//! from a run without it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::common::{now_ns, pin, Args};

/// Where the publisher writes the time it finished writing the value (ns), after the stamp.
pub const WRITTEN_AT: usize = 16;

static ON: AtomicBool = AtomicBool::new(false);

/// A child process takes `--stages yes` from the driver.
pub fn set(a: &Args) {
    ON.store(a.str("stages", "no") == "yes", Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

#[derive(Default)]
struct State {
    spans: BTreeMap<&'static str, Vec<u64>>,
    places: BTreeSet<usize>,
    order: Vec<usize>,
    begin: Option<(Usage, u64)>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

#[derive(Clone, Copy, Default)]
struct Usage {
    user_ticks: u64,
    system_ticks: u64,
    minor: u64,
    major: u64,
    voluntary: u64,
    involuntary: u64,
}

fn usage() -> Usage {
    let mut u = Usage::default();
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
        // Fields after the command's closing parenthesis start at field 3.
        if let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) {
            let words: Vec<&str> = rest.split_whitespace().collect();
            let field = |n: usize| words.get(n - 3).and_then(|w| w.parse().ok()).unwrap_or(0);
            u.minor = field(10);
            u.major = field(12);
            u.user_ticks = field(14);
            u.system_ticks = field(15);
        }
    }
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            let value = || line.split_whitespace().nth(1).and_then(|w| w.parse().ok()).unwrap_or(0);
            if line.starts_with("voluntary_ctxt_switches") {
                u.voluntary = value();
            } else if line.starts_with("nonvoluntary_ctxt_switches") {
                u.involuntary = value();
            }
        }
    }
    u
}

/// Marks the start of the run: usage is reported from here.
pub fn begin() {
    if on() {
        state().lock().expect("lock").begin = Some((usage(), now_ns()));
    }
}

pub fn span(name: &'static str, ns: u64) {
    if on() {
        state().lock().expect("lock").spans.entry(name).or_default().push(ns);
    }
}

/// Notes where a value lay, to count the places a side goes round.
pub fn place(at: *const u8) {
    if on() {
        let mut state = state().lock().expect("lock");
        state.places.insert(at as usize);
        state.order.push(at as usize);
    }
}

/// A subscriber's side of one value: `copied` ns went to copying it out, and it was received at
/// `now`.
pub fn received(value: &[u8], sent: u64, copied: u64, now: u64) {
    if !on() {
        return;
    }
    if let Some(written) = written_at(value) {
        span("1 stamp to written", written.saturating_sub(sent));
        span("2 written to taken", now.saturating_sub(written).saturating_sub(copied));
    }
}

/// Writes the time into a value about to be published.
pub fn write_now(value: &mut [u8]) {
    if on() && value.len() >= WRITTEN_AT + 8 {
        value[WRITTEN_AT..WRITTEN_AT + 8].copy_from_slice(&now_ns().to_le_bytes());
    }
}

pub fn written_at(value: &[u8]) -> Option<u64> {
    let bytes = value.get(WRITTEN_AT..WRITTEN_AT + 8)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

/// `ipc-compare places --size N --k K [--huge yes] [--count C]`: one thread copies a `Vec` of
/// `N` bytes into `K` places of one memfd mapping in turn, and prints the median time of a copy.
pub fn places(a: &Args) {
    let size = a.num("size", 4 << 20) as usize;
    let k = (a.num("k", 2) as usize).max(1);
    let count = (a.num("count", 1000) as usize).max(1);
    pin(a.num("cpu", 1) as usize);
    let len = size * k;
    let fd = rustix::fs::memfd_create("places", rustix::fs::MemfdFlags::CLOEXEC).expect("memfd");
    rustix::fs::ftruncate(&fd, len as u64).expect("ftruncate");
    // SAFETY: a new shared mapping of a memfd this process just sized to `len`.
    let ptr = unsafe {
        rustix::mm::mmap(
            std::ptr::null_mut(),
            len,
            rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
            rustix::mm::MapFlags::SHARED,
            &fd,
            0,
        )
        .expect("mmap")
    };
    if a.str("huge", "no") == "yes" {
        // SAFETY: advice on the mapping made above.
        let advised = unsafe { rustix::mm::madvise(ptr, len, rustix::mm::Advice::LinuxHugepage) };
        advised.expect("madvise");
    }
    // SAFETY: `ptr` is `len` writable bytes for the life of the process; nothing else maps it.
    let all = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len) };
    all.fill(0x5a);
    let source = vec![0u8; size];
    let mut spans = Vec::with_capacity(count);
    for seq in 0..count {
        let at = (seq % k) * size;
        let t = now_ns();
        all[at..at + size].copy_from_slice(&source);
        spans.push(now_ns() - t);
    }
    let mut kept = spans[count / 10..].to_vec();
    kept.sort_unstable();
    println!(
        "places size={size} k={k} huge={} p50={:.1}us p90={:.1}us",
        a.str("huge", "no"),
        kept[kept.len() / 2] as f64 / 1000.0,
        kept[kept.len() * 9 / 10] as f64 / 1000.0
    );
}

/// Prints the report. The first tenth of each span is left out, as the rows' warmup is.
pub fn report(role: &str) {
    if !on() {
        return;
    }
    let state = state().lock().expect("lock");
    let mut line = format!("STAGES {role}:");
    let mut items = 0usize;
    for (name, all) in &state.spans {
        items = items.max(all.len());
        let mut kept = all[all.len() / 10..].to_vec();
        if kept.is_empty() {
            continue;
        }
        kept.sort_unstable();
        let mean = kept.iter().sum::<u64>() / kept.len() as u64;
        let at = |q: usize| kept[(kept.len() - 1) * q / 100] as f64 / 1000.0;
        line += &format!(
            " {name} p50={:.1} p90={:.1} mean={:.1}us;",
            at(50),
            at(90),
            mean as f64 / 1000.0
        );
    }
    line += &format!(" places={};", state.places.len());
    // How many publishes ago each place was last written: `reuse 2:900` is 900 writes to the
    // place written two publishes before.
    let mut reuse: BTreeMap<usize, usize> = BTreeMap::new();
    for (i, at) in state.order.iter().enumerate().skip(state.order.len() / 10) {
        if let Some(back) = state.order[..i].iter().rev().position(|other| other == at) {
            *reuse.entry(back + 1).or_default() += 1;
        }
    }
    if !reuse.is_empty() {
        let text: Vec<String> = reuse.iter().map(|(d, n)| format!("{d}:{n}")).collect();
        line += &format!(" reuse {};", text.join(" "));
    }
    if let Some((before, began)) = state.begin {
        let now = usage();
        let per = |ticks: u64| ticks as f64 * 10_000.0 / items.max(1) as f64;
        line += &format!(
            " items={items} wall={}ms user={:.0}us/item system={:.0}us/item minflt={} majflt={} \
             vcsw={} ivcsw={};",
            (now_ns() - began) / 1_000_000,
            per(now.user_ticks - before.user_ticks),
            per(now.system_ticks - before.system_ticks),
            now.minor - before.minor,
            now.major - before.major,
            now.voluntary - before.voluntary,
            now.involuntary - before.involuntary,
        );
    }
    if let Ok(rollup) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for key in ["AnonHugePages", "ShmemPmdMapped", "Rss"] {
            if let Some(found) = rollup.lines().find(|l| l.starts_with(key)) {
                let kb = found.split_whitespace().nth(1).unwrap_or("?");
                line += &format!(" {key}={kb}kB");
            }
        }
    }
    // One write, so the two sides' lines do not run together.
    line.push('\n');
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
}
