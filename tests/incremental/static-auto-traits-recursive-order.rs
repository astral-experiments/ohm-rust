//@ revisions: bpass1 bpass2 bpass3
//@ compile-flags: -Zthreads=1 -Zincremental-verify-ich

#![crate_type = "lib"]

struct S;
struct Hold(&'static S);

unsafe impl<'a> Sync for S where &'a S: Sync {}

fn require<T: Sync>() {}

// Enter the coinductive cycle at a different point in revision two.
pub fn prime() {
    #[cfg(bpass2)]
    require::<S>();
}

// A new caller forces the same Hold: Sync evaluation in each revision.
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
