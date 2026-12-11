//@ revisions: bpass1 bpass2 bfail3
//@ compile-flags: -Zquery-dep-graph -Zthreads=1

#![feature(rustc_attrs)]
#![allow(internal_features)]
#![crate_type = "lib"]

pub enum Policy {
    First(&'static str),
    #[cfg(bpass2)]
    Second(u64),
    #[cfg(bfail3)]
    Third(*const ()),
}

pub struct Error(pub Policy);

fn require_send_sync<T: Send + Sync>() {}

// The first caller evaluates the obligation again after the variant change.
pub fn first() {
    require_send_sync::<Error>();
    //[bfail3]~^ ERROR cannot be sent between threads safely
    //[bfail3]~| ERROR cannot be shared between threads safely
}

// The added u64 variant leaves the proof unchanged. The second caller can
// reuse its type check, but must be checked again when the proof fails.
#[rustc_clean(cfg = "bpass2", loaded_from_disk = "typeck_root")]
pub fn second() {
    require_send_sync::<Error>();
    //[bfail3]~^ ERROR cannot be sent between threads safely
    //[bfail3]~| ERROR cannot be shared between threads safely
}
