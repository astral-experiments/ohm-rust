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
