//! Synchronization primitives, swapped for loom's under `--cfg loom` so the
//! claim, publish and waiter protocols can be model-checked.

#[cfg(loom)]
pub(crate) use loom::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, Ordering},
};
#[cfg(not(loom))]
pub(crate) use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, Ordering},
};

/// Lock, ignoring poison: every critical section here leaves the data consistent.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An `Option<Arc<T>>` that readers load without locking.
///
/// Backed by `arc-swap` normally. Under loom it is a mutex, which loom can explore;
/// arc-swap's own lock-free protocol is outside what these models check.
pub(crate) struct Swap<T>(
    #[cfg(not(loom))] arc_swap::ArcSwapOption<T>,
    #[cfg(loom)] Mutex<Option<Arc<T>>>,
);

impl<T> Swap<T> {
    pub(crate) fn empty() -> Self {
        #[cfg(not(loom))]
        return Self(arc_swap::ArcSwapOption::empty());
        #[cfg(loom)]
        return Self(Mutex::new(None));
    }

    pub(crate) fn load(&self) -> Option<Arc<T>> {
        #[cfg(not(loom))]
        return self.0.load_full();
        #[cfg(loom)]
        return lock(&self.0).clone();
    }

    pub(crate) fn is_some(&self) -> bool {
        #[cfg(not(loom))]
        return self.0.load().is_some();
        #[cfg(loom)]
        return lock(&self.0).is_some();
    }

    pub(crate) fn swap(&self, value: Option<Arc<T>>) -> Option<Arc<T>> {
        #[cfg(not(loom))]
        return self.0.swap(value);
        #[cfg(loom)]
        return std::mem::replace(&mut *lock(&self.0), value);
    }
}
