//! A script that duplicates a variable in sequential assignments (`A=$A$A`)
//! asks the shell parser for exponentially more memory than its source, since
//! each assignment stores the whole expanded value and the next one copies it
//! twice. Parsing stays within a fixed budget: past it the variable is
//! dropped and the word is a dynamic shell uncertainty.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use turborepo_trace_tasks::shell;

/// Doublings in the reported script. Each line is eight bytes of source, so
/// twenty of them fit in a couple hundred bytes of `package.json`, while the
/// unbounded parser holds 10 × 2²⁰ bytes of the value at the last one.
const DOUBLINGS: usize = 22;

/// Ceiling for parsing that script, which costs a few hundred kB. The
/// unbounded parser peaks tens of megabytes here and doubles for every
/// assignment added.
const BUDGET: usize = 16 * 1024 * 1024;

/// The live heap, and its high-water mark, so one parse can be measured.
struct Counted;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static MEASUREMENT: Mutex<()> = Mutex::new(());

impl Counted {
    fn add(n: usize) {
        let live = LIVE.fetch_add(n, Ordering::Relaxed) + n;
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            Self::add(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            Self::add(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, layout) }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new) };
        if !q.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            Self::add(new);
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counted = Counted;

/// A seed assignment followed by one that doubles the value per line.
fn doubling_script(doublings: usize) -> String {
    let mut script = String::from("A=0123456789\n");
    for _ in 0..doublings {
        script.push_str("A=$A$A\n");
    }
    script.push_str("node build.js $A\n");
    script
}

#[test]
fn a_doubling_script_stays_within_the_expansion_budget() {
    let _measurement = MEASUREMENT.lock().unwrap();
    let script = doubling_script(DOUBLINGS);
    let env = BTreeMap::new();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let parsed = shell::parse(&script, Path::new("/r/pkg"), &env);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    assert!(
        peak < BUDGET,
        "{DOUBLINGS} doublings peaked at {} MB, over the {} MB budget",
        peak / (1024 * 1024),
        BUDGET / (1024 * 1024)
    );
    assert!(!parsed.uncertainties.is_empty());
    assert!(parsed.expansion_budget_exhausted);
}

fn parse_peak(script: &str) -> usize {
    let env = BTreeMap::new();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let parsed = shell::parse(script, Path::new("/r/pkg"), &env);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    drop(parsed);
    peak
}

/// Security regressions: post-budget array amplification, oversized path
/// classification, and array/snapshot attacks stay within the parse budget.
#[test]
fn snapshot_and_expansion_amplification_stay_bounded() {
    let _measurement = MEASUREMENT.lock().unwrap();
    let mut amplified = format!("A={}\n", "x".repeat(4096));
    for _ in 0..17 {
        amplified.push_str("echo $A\n");
    }
    amplified.push_str(&format!("V={}\narr=(\n", "y".repeat(200)));
    for _ in 0..800 {
        amplified.push_str(&"\"$V\" ".repeat(16));
    }
    amplified.push_str("\n)\n");
    amplified.push_str(&"\"${arr[@]}\"\n".repeat(16));
    let peak = parse_peak(&amplified);
    assert!(
        peak < BUDGET,
        "post-budget array amplification peaked at {} MB",
        peak / (1024 * 1024)
    );

    let big = "x".repeat(1_000_000);
    let mut classified = format!("BIG={big}\n");
    for _ in 0..500 {
        classified.push_str("echo $BIG\n");
    }
    let peak = parse_peak(&classified);
    assert!(
        peak < BUDGET,
        "oversized value classification peaked at {} MB",
        peak / (1024 * 1024)
    );

    let mut arrays = format!("BIG={big}\n");
    for i in 0..500 {
        arrays.push_str(&format!("arr{i}=(echo $UNKNOWN)\n"));
    }
    let peak = parse_peak(&arrays);
    assert!(
        peak < BUDGET,
        "uninvoked array snapshots peaked at {} MB",
        peak / (1024 * 1024)
    );
}
