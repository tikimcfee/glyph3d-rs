//! Locks that outlive a panic.
//!
//! A `std::sync::Mutex` is poisoned when a thread panics while holding it, and every later
//! `lock()` returns an error. Unwrapping that error turns one thread's panic into a panic of
//! every thread that shares the lock: a terminal's session thread that fails takes the event
//! loop with it the next time the loop reads that terminal's published screen.
//!
//! The mutexes in these crates guard queues, tables and slots that are whole between statements,
//! so [`Locked::locked`] and [`recover`] take the guard as it stands. A thread whose panic left
//! more than that behind says so itself (a session thread publishes that it stopped); the lock
//! is not where that is reported.

use std::sync::{LockResult, Mutex, MutexGuard, PoisonError};

/// `lock()` that takes the guard whether or not another thread panicked while holding it.
pub trait Locked<T: ?Sized> {
    /// Locks, recovering the guard from a poisoned mutex.
    fn locked(&self) -> MutexGuard<'_, T>;
}

impl<T: ?Sized> Locked<T> for Mutex<T> {
    fn locked(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The guard out of a `Condvar` wait (`wait`, `wait_timeout`, `wait_while`), poisoned or not.
pub fn recover<G>(waited: LockResult<G>) -> G {
    waited.unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Condvar};
    use std::time::Duration;

    #[test]
    fn a_lock_a_panicking_thread_held_is_still_taken_with_what_it_wrote() {
        let shared = Arc::new(Mutex::new(vec![1u32]));
        let writer = Arc::clone(&shared);
        let died = std::thread::spawn(move || {
            let mut guard = writer.lock().unwrap();
            guard.push(2);
            panic!("holding the lock");
        })
        .join();
        assert!(died.is_err());
        assert!(shared.lock().is_err(), "the mutex is poisoned");
        assert_eq!(*shared.locked(), [1, 2]);
        shared.locked().push(3);
        assert_eq!(*shared.locked(), [1, 2, 3]);
    }

    #[test]
    fn a_wait_on_a_poisoned_mutex_hands_back_its_guard() {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let poisoner = Arc::clone(&pair);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.0.lock().unwrap();
            panic!("holding the lock");
        })
        .join();
        let (mutex, cv) = &*pair;
        let (guard, timed_out) = recover(cv.wait_timeout(mutex.locked(), Duration::from_millis(1)));
        assert!(timed_out.timed_out());
        assert!(!*guard);
    }
}
