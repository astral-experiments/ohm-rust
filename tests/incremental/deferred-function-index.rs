//@ revisions: bpass1 bpass2 bfail3
//@ compile-flags: -Zquery-dep-graph

#![crate_type = "lib"]
#![feature(rustc_attrs)]
#![allow(internal_features)]

pub struct Entry<T> {
    #[cfg(any(bpass1, bpass2))]
    value: T,
    #[cfg(bfail3)]
    other: T,
}

// Metadata needs the generic parameters even when the body stays green.
// Removing the field must make rustc visit the body and report its use.
#[rustc_clean(cfg = "bpass2", loaded_from_disk = "typeck_root")]
pub fn read<T>(entry: &Entry<T>) -> &T {
    &entry.value
    //[bfail3]~^ ERROR no field `value`
}

// Switch between a leaf and a function with a nested body.
pub fn count(input: &str) -> usize {
    #[cfg(bpass2)]
    let _len = |s: &str| s.len();
    input.len()
}
