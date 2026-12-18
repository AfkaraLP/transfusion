//! Tasks run on OS threads, but only one of them runs interpreter code at a time: each holds the global
//! interpreter lock while it runs and gives it up only while it blocks (channel receive, join, flag wait,
//! sleep). Interpreter values are `Rc`-based and not thread safe; the lock hands them from thread to thread
//! with the needed happens-before edges, so no two threads ever touch them at once.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

static LOCK: Mutex<()> = Mutex::new(());
static CV: Condvar = Condvar::new();
/// Number of task threads alive; when zero, blocking never needs to give up the lock.
pub static TASKS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static HELD: RefCell<Option<MutexGuard<'static, ()>>> = const { RefCell::new(None) };
}

pub fn acquire() {
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    HELD.with(|h| *h.borrow_mut() = Some(g));
}

pub fn release() {
    HELD.with(|h| drop(h.borrow_mut().take()));
}

pub fn active() -> bool {
    TASKS.load(Ordering::SeqCst) > 0
}

#[allow(non_snake_case)]
pub fn CV_NOTIFY() {
    CV.notify_all();
}

/// Wake every thread blocked in `wait`.
pub fn notify() {
    if active() {
        CV.notify_all();
    }
}

/// Give up the lock until notified or until `timeout` passes. Returns false if no other thread could
/// ever wake us (no tasks), so the caller would block forever.
pub fn wait(timeout: Option<Duration>) -> bool {
    if !active() {
        if let Some(t) = timeout {
            std::thread::sleep(t);
            return true;
        }
        return false;
    }
    HELD.with(|h| {
        let g = h.borrow_mut().take();
        let g = match g {
            Some(g) => g,
            None => LOCK.lock().unwrap_or_else(|e| e.into_inner()),
        };
        let g = match timeout {
            // a bounded wait keeps a missed wakeup from hanging forever
            None => CV.wait_timeout(g, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0,
            Some(t) => CV.wait_timeout(g, t).unwrap_or_else(|e| e.into_inner()).0,
        };
        *h.borrow_mut() = Some(g);
    });
    true
}

/// Run a blocking operation without the lock.
pub fn blocking<T>(f: impl FnOnce() -> T) -> T {
    if !active() {
        return f();
    }
    release();
    let r = f();
    acquire();
    r
}

pub fn sleep(d: Duration) {
    if !active() {
        std::thread::sleep(d);
        return;
    }
    let end = Instant::now() + d;
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        blocking(|| std::thread::sleep((end - now).min(Duration::from_millis(20))));
    }
}

/// Moves a non-Send payload to another thread. Sound only because the receiving thread touches it
/// solely while holding the interpreter lock.
pub struct Smuggle<T>(pub T);
unsafe impl<T> Send for Smuggle<T> {}
