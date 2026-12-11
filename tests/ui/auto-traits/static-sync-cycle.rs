//@ check-pass
#![crate_type = "lib"]
#![recursion_limit = "4"]
#![allow(dead_code)]

// The recursive Sync obligation returns to a shared reference with a
// different lifetime. Using a more precise evaluation key on the cycle
// stack would make this proof exceed the recursion limit.
struct Node(&'static Node);

trait Check {
    fn check();
}

impl<T: Sync> Check for T {
    fn check() {}
}

pub fn check<'a>() {
    <&'a Node>::check();
}
