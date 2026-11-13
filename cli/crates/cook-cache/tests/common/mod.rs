#![allow(dead_code)]
//! A test `Spread` that runs every index on its own thread, and a per-thread
//! switch the restore tests read, so a case can be replayed under it.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use cook_cache::Spread;

pub struct Threaded;

/// How many spreads the threaded runs have made, so a test can prove it ran.
pub static SPREADS: AtomicUsize = AtomicUsize::new(0);

impl Spread for Threaded {
    fn spread(&self, n: usize, job: &(dyn Fn(usize) + Sync)) {
        SPREADS.fetch_add(1, Ordering::Relaxed);
        std::thread::scope(|s| {
            for i in 0..n {
                s.spawn(move || job(i));
            }
        });
    }
}

thread_local!(static THREADED: Cell<bool> = const { Cell::new(false) });

/// The `spread` a restore context in these tests uses: serial unless the
/// running test (thread) has called [`threaded`].
pub fn spread() -> Option<&'static dyn Spread> {
    THREADED.with(Cell::get).then_some(&Threaded as &dyn Spread)
}

/// Runs `cases` with every restore context spread across threads.
pub fn threaded(cases: impl FnOnce()) {
    let before = SPREADS.load(Ordering::Relaxed);
    THREADED.with(|t| t.set(true));
    cases();
    THREADED.with(|t| t.set(false));
    assert!(SPREADS.load(Ordering::Relaxed) > before, "the cases never went through the threaded spread");
}
