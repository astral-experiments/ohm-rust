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
    data: FxHashMap<Handle, T>,
    // Most token streams are consumed a few RPCs after their allocation. Store
    // these directly and move long-lived streams to the map on collision.
    last: u32,
    slots: Vec<Option<(Handle, T)>>,
}

impl<T> OwnedStore<T> {
    pub(super) fn new(counter: &'static AtomicU32) -> Self {
        // Ensure the handle counter isn't 0, which would panic later,
        // when `NonZero::new` (aka `Handle::new`) is called in `alloc`.
        assert_ne!(counter.load(Ordering::Relaxed), 0);

        OwnedStore { counter, data: FxHashMap::default(), last: 0, slots: Vec::new() }
    }
}

impl<T> OwnedStore<T> {
    const SLOTS: usize = 64;

    fn next_handle(&self) -> Handle {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        Handle::new(counter).expect("`proc_macro` handle counter overflowed")
    }

    pub(super) fn alloc(&mut self, x: T) -> Handle {
        let handle = self.next_handle();
        assert!(handle.get() > self.last, "`proc_macro` handle counter overflowed");
        self.last = handle.get();
        if self.slots.is_empty() {
            self.slots.resize_with(Self::SLOTS, || None);
        }
        let slot = &mut self.slots[handle.get() as usize % Self::SLOTS];
        if let Some((old, value)) = slot.replace((handle, x)) {
            assert!(self.data.insert(old, value).is_none());
        }
        handle
    }

    pub(super) fn take(&mut self, h: Handle) -> T {
        if let Some(slot) = self.slots.get_mut(h.get() as usize % Self::SLOTS)
            && slot.as_ref().is_some_and(|(handle, _)| *handle == h)
        {
            return slot.take().unwrap().1;
        }
        self.data.remove(&h).expect("use-after-free in `proc_macro` handle")
    }
}

impl<T> Index<Handle> for OwnedStore<T> {
    type Output = T;
    fn index(&self, h: Handle) -> &T {
        if let Some(Some((handle, value))) = self.slots.get(h.get() as usize % Self::SLOTS)
            && *handle == h
        {
            return value;
        }
        self.data.get(&h).expect("use-after-free in `proc_macro` handle")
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
