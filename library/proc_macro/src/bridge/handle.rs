//! Server-side handles and storage for per-handle data.

use std::hash::Hash;
use std::num::NonZero;
use std::ops::Index;
use std::sync::atomic::{AtomicU32, Ordering};

use super::fxhash::FxHashMap;

pub(super) type Handle = NonZero<u32>;

/// A store that associates values of type `T` with numeric handles. A value can
/// be looked up using its handle.
pub(super) struct OwnedStore<T: 'static> {
    counter: &'static AtomicU32,
    first: u32,
    consecutive: Vec<Option<T>>,
    data: FxHashMap<Handle, T>,
}

impl<T> OwnedStore<T> {
    pub(super) fn new(counter: &'static AtomicU32) -> Self {
        // Ensure the handle counter isn't 0, which would panic later,
        // when `NonZero::new` (aka `Handle::new`) is called in `alloc`.
        assert_ne!(counter.load(Ordering::Relaxed), 0);

        OwnedStore { counter, first: 0, consecutive: Vec::new(), data: FxHashMap::default() }
    }
}

impl<T> OwnedStore<T> {
    fn next_handle(&self) -> Handle {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        Handle::new(counter).expect("`proc_macro` handle counter overflowed")
    }

    pub(super) fn alloc(&mut self, x: T) -> Handle {
        let handle = self.next_handle();
        if self.first == 0 {
            self.first = handle.get();
        }
        // Handles usually form a dense prefix. Cap it because taken handles
        // leave holes. Long-running or interleaved allocations use the map.
        if self.consecutive.len() < 16_384
            && handle.get().checked_sub(self.first) == Some(self.consecutive.len() as u32)
            && self.data.is_empty()
        {
            self.consecutive.push(Some(x));
        } else {
            // A client can catch a panic from a wrapping handle counter.
            // Reject collisions with either store after such a wrap.
            assert!(handle.get().wrapping_sub(self.first) as usize >= self.consecutive.len());
            let std::collections::hash_map::Entry::Vacant(slot) = self.data.entry(handle) else {
                panic!("`proc_macro` handle counter overflowed");
            };
            slot.insert(x);
        }
        handle
    }

    pub(super) fn take(&mut self, h: Handle) -> T {
        match self.consecutive.get_mut(h.get().wrapping_sub(self.first) as usize) {
            Some(slot) => slot.take(),
            None => self.data.remove(&h),
        }
        .expect("use-after-free in `proc_macro` handle")
    }
}

impl<T> Index<Handle> for OwnedStore<T> {
    type Output = T;
    fn index(&self, h: Handle) -> &T {
        match self.consecutive.get(h.get().wrapping_sub(self.first) as usize) {
            Some(slot) => slot.as_ref(),
            None => self.data.get(&h),
        }
        .expect("use-after-free in `proc_macro` handle")
    }
}

/// Like `OwnedStore`, but avoids storing any value more than once.
pub(super) struct InternedStore<T: 'static> {
    // Spans stay live until the invocation ends. Consecutive handles can index them directly.
    first: u32,
    consecutive: Vec<T>,
    interleaved: OwnedStore<T>,
    interner: FxHashMap<T, Handle>,
}

impl<T: Copy + Eq + Hash> InternedStore<T> {
    pub(super) fn new(counter: &'static AtomicU32) -> Self {
        InternedStore {
            first: 0,
            consecutive: Vec::new(),
            interleaved: OwnedStore::new(counter),
            interner: FxHashMap::default(),
        }
    }

    pub(super) fn alloc(&mut self, x: T) -> Handle {
        *self.interner.entry(x).or_insert_with(|| {
            let handle = self.interleaved.next_handle();
            if self.consecutive.is_empty() {
                self.first = handle.get();
            }
            let offset = handle.get().checked_sub(self.first).map(|n| n as usize);
            if offset == Some(self.consecutive.len()) && self.interleaved.data.is_empty() {
                self.consecutive.push(x);
            } else {
                // Nested or concurrent invocations may share the counter.
                assert!(offset.is_none_or(|n| n >= self.consecutive.len()));
                assert!(self.interleaved.data.insert(handle, x).is_none());
            }
            handle
        })
    }

    pub(super) fn copy(&mut self, h: Handle) -> T {
        h.get()
            .checked_sub(self.first)
            .and_then(|n| self.consecutive.get(n as usize))
            .copied()
            .unwrap_or_else(|| self.interleaved[h])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_streams_preserve_live_handles() {
        static COUNTER: AtomicU32 = AtomicU32::new(1);
        let mut a = OwnedStore::new(&COUNTER);
        let mut b = OwnedStore::new(&COUNTER);
        let first = a.alloc(1);
        let other = b.alloc(2);
        let last = a.alloc(3);
        assert_eq!(a[last], 3);
        assert_eq!(a.take(last), 3);
        assert_eq!(a[first], 1);
        assert_eq!(b.take(other), 2);
        assert_eq!(a.take(first), 1);
    }

    #[test]
    #[should_panic(expected = "use-after-free")]
    fn taken_streams_are_invalid() {
        static COUNTER: AtomicU32 = AtomicU32::new(1);
        let mut streams = OwnedStore::new(&COUNTER);
        let first = streams.alloc(1);
        streams.take(first);
        streams.take(first);
    }

    #[test]
    #[should_panic]
    fn wrapped_handle_cannot_alias_live_stream() {
        static COUNTER: AtomicU32 = AtomicU32::new(1);
        let mut streams = OwnedStore::new(&COUNTER);
        let first = streams.alloc(1);
        COUNTER.store(first.get(), Ordering::Relaxed);
        streams.alloc(2);
    }

    #[test]
    fn wrapped_handle_cannot_shadow_interleaved_stream() {
        static COUNTER: AtomicU32 = AtomicU32::new(1);
        let mut a = OwnedStore::new(&COUNTER);
        let mut b = OwnedStore::new(&COUNTER);
        a.alloc(1);
        let gap = b.alloc(2);
        let last = a.alloc(3);
        // Simulate a client catching the overflow panic and continuing.
        COUNTER.store(gap.get(), Ordering::Relaxed);
        a.alloc(4);
        let collision = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a.alloc(5)));
        assert!(collision.is_err());
        assert_eq!(a.take(last), 3);
    }
}
