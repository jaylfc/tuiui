//! Wakes a thread when there is something to do for it, so that it sleeps while
//! nothing happens: the app server's connection threads, and the desktop loop.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// One thread that waits for changes.
pub struct Waiter {
    thread: Thread,
    news: AtomicBool,
    since: Instant,
    /// When the last change came, in nanoseconds after `since`.
    last: AtomicU64,
    /// The bytes that apps wrote since the last look.
    output: AtomicUsize,
}

impl Waiter {
    /// Something changed. The flag stays set until the thread looks, so a flood
    /// of changes wakes it only once.
    pub fn set(&self, output: usize) {
        self.output.fetch_add(output, Ordering::SeqCst);
        self.last.store(self.since.elapsed().as_nanos() as u64, Ordering::SeqCst);
        if !self.news.swap(true, Ordering::SeqCst) {
            self.thread.unpark();
        }
    }

    pub fn is_set(&self) -> bool {
        self.news.load(Ordering::SeqCst)
    }

    /// Sleep until something changed or `until` is reached. The registered
    /// thread only.
    pub fn wait_until(&self, until: Instant) {
        while !self.is_set() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::park_timeout(left);
        }
    }

    /// When the last change came.
    pub fn last_change(&self) -> Instant {
        self.since + Duration::from_nanos(self.last.load(Ordering::SeqCst))
    }

    /// The bytes that apps wrote since the last look.
    pub fn output(&self) -> usize {
        self.output.load(Ordering::SeqCst)
    }

    /// Call BEFORE looking at the apps: a change during the look sets it again.
    pub fn clear(&self) {
        self.output.store(0, Ordering::SeqCst);
        self.news.swap(false, Ordering::SeqCst);
    }
}

/// All threads that wait for the same changes.
#[derive(Clone, Default)]
pub struct Wakers(Arc<Mutex<Vec<Weak<Waiter>>>>);

impl Wakers {
    /// Register the calling thread. It is forgotten when the result is dropped.
    pub fn register(&self) -> Arc<Waiter> {
        let waiter = Arc::new(Waiter { thread: std::thread::current(), news: AtomicBool::new(true), since: Instant::now(), last: AtomicU64::new(0), output: AtomicUsize::new(0) });
        let mut list = self.list();
        // Without a change nobody else takes the ended connections out.
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&waiter));
        drop(list);
        waiter
    }

    /// Call AFTER the change. No other lock is ever taken under the one here.
    pub fn wake_all(&self) {
        self.wake_for_output(0);
    }

    /// The same after an app wrote `bytes`.
    pub fn wake_for_output(&self, bytes: usize) {
        self.list().retain(|w| w.upgrade().map(|w| w.set(bytes)).is_some());
    }

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<Weak<Waiter>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing happens in the apps, and many short connections come and go.
    #[test]
    fn a_connection_that_ended_is_forgotten_without_a_change() {
        let wakers = Wakers::default();
        let open = wakers.register();
        for _ in 0..100 {
            drop(wakers.register());
        }
        assert!(wakers.list().len() <= 2, "{} entries", wakers.list().len());
        open.clear();
        wakers.wake_all();
        assert!(open.is_set());
    }
}
