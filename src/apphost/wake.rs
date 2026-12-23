//! Wakes the app server's connection threads when there is something to send,
//! so that they sleep while nothing happens.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::Thread;

/// One connection thread that waits for changes.
pub struct Waiter {
    thread: Thread,
    news: AtomicBool,
}

impl Waiter {
    /// Something changed. The flag stays set until the thread looks, so a flood
    /// of changes wakes it only once.
    pub fn set(&self) {
        if !self.news.swap(true, Ordering::SeqCst) {
            self.thread.unpark();
        }
    }

    pub fn is_set(&self) -> bool {
        self.news.load(Ordering::SeqCst)
    }

    /// Call BEFORE looking at the apps: a change during the look sets it again.
    pub fn clear(&self) {
        self.news.swap(false, Ordering::SeqCst);
    }
}

/// All connection threads of one app host.
#[derive(Clone, Default)]
pub struct Wakers(Arc<Mutex<Vec<Weak<Waiter>>>>);

impl Wakers {
    /// Register the calling thread. It is forgotten when the result is dropped.
    pub fn register(&self) -> Arc<Waiter> {
        let waiter = Arc::new(Waiter { thread: std::thread::current(), news: AtomicBool::new(true) });
        self.list().push(Arc::downgrade(&waiter));
        waiter
    }

    /// Call AFTER the change. No other lock is ever taken under the one here.
    pub fn wake_all(&self) {
        self.list().retain(|w| w.upgrade().map(|w| w.set()).is_some());
    }

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<Weak<Waiter>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}
