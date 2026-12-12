//@ revisions: bpass1 bpass2 bpass3
//@ compile-flags: -Zthreads=1 -Zincremental-verify-ich

#![crate_type = "lib"]

type S = str;
struct Hold(&'static S);

trait Ext {
    fn need();
}

impl<T: Send> Ext for T {
    fn need() {}
}

fn require<T: Send>() {}

// Only the middle revision evaluates the erased reference first.
pub fn prime<'a>() {
    #[cfg(bpass2)]
    <&'a S>::need();
}

// A different caller forces the same Hold: Send evaluation each time.
#[cfg(bpass1)]
pub fn first() {
    require::<Hold>();
}

#[cfg(bpass2)]
pub fn second() {
    require::<Hold>();
}

#[cfg(bpass3)]
pub fn third() {
    require::<Hold>();
}
