//@ check-pass
//@ compile-flags: -Zthreads=1
#![crate_type = "lib"]
#![recursion_limit = "4"]
#![allow(dead_code)]

type S = u8;
struct Hold(&'static S);
struct C<T>(T);

trait Ext {
    fn need();
}

impl<T: Sync> Ext for T {
    fn need() {}
}

// Both calls should use the same erased key for the reference. The second
// call has less recursion depth available when it reaches that goal.
fn first() {
    Hold::need();
}

fn second<'a>() {
    <C<C<&'a S>>>::need();
}
