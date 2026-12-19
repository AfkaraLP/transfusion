//! Thread-safe stand-ins, under the names the interpreter uses, for `Rc`, `RefCell` and `Cell`: `fork`
//! tasks run in parallel on OS threads and share the program and copy-on-write values.

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub use std::sync::Arc as Rc;

/// Interior mutability through a read-write lock, with `RefCell`'s method names. Readers never
/// wait behind a queued writer, so a thread may borrow again while it holds a borrow (as with
/// `RefCell`); a thread that borrows mutably while it holds a borrow deadlocks where `RefCell`
/// would panic.
pub struct RefCell<T> {
    /// `WRITER`, or the number of readers; plus `WAITERS` when a thread sleeps on it.
    state: AtomicU32,
    value: UnsafeCell<T>,
}

const WRITER: u32 = 1 << 31;
const WAITERS: u32 = 1 << 30;

// SAFETY: the lock gives shared access to readers and unique access to one writer
unsafe impl<T: Send> Send for RefCell<T> {}
unsafe impl<T: Send + Sync> Sync for RefCell<T> {}

impl<T: Default> Default for RefCell<T> {
    fn default() -> RefCell<T> {
        RefCell::new(T::default())
    }
}

impl<T> RefCell<T> {
    pub const fn new(v: T) -> RefCell<T> {
        RefCell { state: AtomicU32::new(0), value: UnsafeCell::new(v) }
    }

    pub fn borrow(&self) -> Ref<'_, T> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s & WRITER == 0 {
                if self.state.compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    return Ref { cell: self };
                }
                continue;
            }
            let s = self.state.fetch_or(WAITERS, Ordering::Relaxed) | WAITERS;
            if s & WRITER != 0 {
                futex_wait(&self.state, s);
            }
        }
    }

    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s & !WAITERS == 0 {
                if self.state.compare_exchange_weak(s, s | WRITER, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    return RefMut { cell: self };
                }
                continue;
            }
            let s = self.state.fetch_or(WAITERS, Ordering::Relaxed) | WAITERS;
            if s & !WAITERS != 0 {
                futex_wait(&self.state, s);
            }
        }
    }

    fn release_read(&self) {
        let prev = self.state.fetch_sub(1, Ordering::Release);
        if prev & WAITERS != 0 && prev & !WAITERS == 1 {
            self.state.fetch_and(!WAITERS, Ordering::Relaxed);
            futex_wake_all(&self.state);
        }
    }

    fn release_write(&self) {
        if self.state.swap(0, Ordering::Release) & WAITERS != 0 {
            futex_wake_all(&self.state);
        }
    }

    pub fn replace(&self, v: T) -> T {
        std::mem::replace(&mut *self.borrow_mut(), v)
    }
    pub fn take(&self) -> T
    where
        T: Default,
    {
        std::mem::take(&mut *self.borrow_mut())
    }
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

pub struct Ref<'a, T> {
    cell: &'a RefCell<T>,
}

impl<T> Deref for Ref<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: a read borrow is held
        unsafe { &*self.cell.value.get() }
    }
}

impl<T> Drop for Ref<'_, T> {
    fn drop(&mut self) {
        self.cell.release_read()
    }
}

pub struct RefMut<'a, T> {
    cell: &'a RefCell<T>,
}

impl<T> Deref for RefMut<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the write borrow is held
        unsafe { &*self.cell.value.get() }
    }
}

impl<T> DerefMut for RefMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the write borrow is held
        unsafe { &mut *self.cell.value.get() }
    }
}

impl<T> Drop for RefMut<'_, T> {
    fn drop(&mut self) {
        self.cell.release_write()
    }
}

#[cfg(target_os = "linux")]
fn futex_wait(a: &AtomicU32, expected: u32) {
    // SAFETY: a valid aligned u32 for the call; it returns at once if the value changed
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            a.as_ptr(),
            libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
            expected,
            std::ptr::null::<libc::timespec>(),
        );
    }
}

#[cfg(target_os = "linux")]
fn futex_wake_all(a: &AtomicU32) {
    // SAFETY: as above
    unsafe {
        libc::syscall(libc::SYS_futex, a.as_ptr(), libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, i32::MAX);
    }
}

#[cfg(not(target_os = "linux"))]
fn futex_wait(a: &AtomicU32, expected: u32) {
    if a.load(Ordering::Relaxed) == expected {
        std::thread::yield_now();
    }
}

#[cfg(not(target_os = "linux"))]
fn futex_wake_all(_: &AtomicU32) {}

impl<T: Clone> Clone for RefCell<T> {
    fn clone(&self) -> RefCell<T> {
        RefCell::new(self.borrow().clone())
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for RefCell<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.borrow().fmt(f)
    }
}

/// An inline cache of two `u32`s, updated atomically as a pair.
pub struct Cell<T>(AtomicU64, PhantomData<T>);

impl Cell<(u32, u32)> {
    pub const fn new(v: (u32, u32)) -> Cell<(u32, u32)> {
        Cell(AtomicU64::new(((v.0 as u64) << 32) | v.1 as u64), PhantomData)
    }
    pub fn get(&self) -> (u32, u32) {
        let x = self.0.load(Ordering::Relaxed);
        ((x >> 32) as u32, x as u32)
    }
    pub fn set(&self, v: (u32, u32)) {
        self.0.store(((v.0 as u64) << 32) | v.1 as u64, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_and_writers() {
        let c = Rc::new(RefCell::new(0u64));
        let ts: Vec<_> = (0..8)
            .map(|i| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..20000 {
                        if i % 2 == 0 {
                            *c.borrow_mut() += 1;
                        } else {
                            // a nested read while writers queue must not deadlock
                            let a = c.borrow();
                            let b = c.borrow();
                            assert_eq!(*a, *b);
                        }
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(*c.borrow(), 4 * 20000);
    }
}
