//! Tasks run in parallel on OS threads. Interpreter values are copy-on-write behind atomic reference
//! counts, and what tasks share mutably (task results, channels, layer state, the program's caches)
//! sits behind locks (see `shared`). What remains here is waiting: a task that waits for another
//! (join, channel, flag) re-checks its condition after every `notify`.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

static LOCK: Mutex<()> = Mutex::new(());
static CV: Condvar = Condvar::new();
/// Bumped by every `notify`, so a waiter can tell that something changed since it last looked.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Number of task threads alive; when zero, nothing could ever wake a waiter.
pub static TASKS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The generation this thread saw when its last `wait` returned.
    static SEEN: Cell<u64> = const { Cell::new(u64::MAX) };
}

pub fn active() -> bool {
    TASKS.load(Ordering::SeqCst) > 0
}

/// Wake every thread blocked in `wait`: call after changing what a waiter checks.
pub fn notify() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    GENERATION.fetch_add(1, Ordering::SeqCst);
    CV.notify_all();
}

/// Block until a `notify` this thread has not yet seen, or until `timeout` passes. Callers check
/// their condition, then wait, in a loop: a notify between the check and the wait makes the wait
/// return at once. Returns false if no other thread could ever wake us (no tasks), so the caller
/// would block forever.
pub fn wait(timeout: Option<Duration>) -> bool {
    if !active() {
        if let Some(t) = timeout {
            std::thread::sleep(t);
            return true;
        }
        return false;
    }
    let mut g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let seen = SEEN.with(|s| s.get());
    if GENERATION.load(Ordering::SeqCst) == seen {
        // a bounded wait keeps a task that exits without notifying from hanging us
        let t = timeout.unwrap_or(Duration::from_millis(50));
        g = CV.wait_timeout(g, t).unwrap_or_else(|e| e.into_inner()).0;
    }
    SEEN.with(|s| s.set(GENERATION.load(Ordering::SeqCst)));
    drop(g);
    true
}

/// Run a blocking operation. Tasks no longer share a lock, so this is just the call; it marks
/// the places a lock would have to be given up.
pub fn blocking<T>(f: impl FnOnce() -> T) -> T {
    f()
}

pub fn sleep(d: Duration) {
    std::thread::sleep(d);
}
