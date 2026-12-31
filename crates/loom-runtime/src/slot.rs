//! Shared late-bound mutable optional value slot with poison-tolerant locking.

use std::fmt;
use std::sync::{Arc, Mutex};

/// Zero-overhead shared slot holding an optional value behind a mutex.
///
/// Centralizes poison-tolerant locking (`unwrap_or_else(|e| e.into_inner())`)
/// so late-bound brokers, sinks, leases, formatters, and cancellation tokens
/// handle poisoned locks uniformly without duplicating boilerplate.
pub struct SharedSlot<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for SharedSlot<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Default for SharedSlot<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> fmt::Debug for SharedSlot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.try_lock() {
            Ok(guard) => f
                .debug_struct("SharedSlot")
                .field("occupied", &guard.is_some())
                .finish(),
            Err(_) => f
                .debug_struct("SharedSlot")
                .field("occupied", &"<locked>")
                .finish(),
        }
    }
}

impl<T> SharedSlot<T> {
    /// Creates a slot initialized with `Some(value)`.
    pub fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }

    /// Creates an empty slot (`None`).
    pub fn empty() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }

    /// Returns a cloned copy of the stored value, if present.
    pub fn get(&self) -> Option<T>
    where
        T: Clone,
    {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Stores `value`, overwriting any previous occupant.
    pub fn set(&self, value: Option<T>) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = value;
    }

    /// Replaces the stored value and returns the previous occupant.
    pub fn replace(&self, value: Option<T>) -> Option<T> {
        std::mem::replace(
            &mut *self.0.lock().unwrap_or_else(|error| error.into_inner()),
            value,
        )
    }

    /// Removes and returns the stored value, leaving `None`.
    pub fn take(&self) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    /// Removes and returns the stored value only when `predicate` returns `true`.
    pub fn take_if(&self, predicate: impl FnOnce(&T) -> bool) -> Option<T> {
        let mut guard = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if guard.as_ref().is_some_and(predicate) {
            guard.take()
        } else {
            None
        }
    }

    /// Inspects the stored value under the slot lock without cloning.
    pub fn with_ref<R>(&self, f: impl FnOnce(Option<&T>) -> R) -> R {
        let guard = self.0.lock().unwrap_or_else(|error| error.into_inner());
        f(guard.as_ref())
    }

    /// Clears the slot to `None`.
    pub fn clear(&self) {
        self.set(None);
    }

    /// Returns `true` when the slot currently holds `Some(_)`.
    pub fn is_some(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    /// Returns `true` when both handles reference the same underlying slot.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }
}

#[cfg(test)]
mod tests {
    use super::SharedSlot;

    #[test]
    fn shared_slot_basic_lifecycle_and_clone_identity() {
        let slot: SharedSlot<u32> = SharedSlot::empty();
        assert!(!slot.is_some());
        assert_eq!(slot.get(), None);

        let alias = slot.clone();
        assert!(SharedSlot::ptr_eq(&slot, &alias));

        slot.set(Some(42));
        assert!(alias.is_some());
        assert_eq!(alias.get(), Some(42));
        assert_eq!(alias.replace(Some(99)), Some(42));
        assert_eq!(slot.take_if(|v| *v == 42), None);
        assert_eq!(slot.take_if(|v| *v == 99), Some(99));
        assert!(!slot.is_some());

        slot.set(Some(7));
        slot.clear();
        assert_eq!(slot.take(), None);
    }

    #[test]
    fn shared_slot_recovers_from_poisoned_mutex() {
        let slot = SharedSlot::new(10u32);
        let poisoned = slot.clone();
        let handle = std::thread::spawn(move || {
            let _guard = poisoned.0.lock().unwrap();
            panic!("poison slot mutex");
        });
        assert!(handle.join().is_err());

        assert_eq!(slot.get(), Some(10));
        slot.set(Some(20));
        assert_eq!(slot.take(), Some(20));
        assert!(!slot.is_some());
    }
}
