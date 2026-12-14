//@ revisions: cpass1 cpass2 bfail3
//@ compile-flags: -Zquery-dep-graph -Zthreads=1
#![feature(decl_macro, rustc_attrs)]
#![allow(internal_features)]
#![crate_type = "lib"]

// Only the field position changes in the second revision.
#[cfg(any(cpass1, cpass2))]
pub struct Record {
    #[cfg(cpass1)]
    pub value: u8,
    #[cfg(cpass2)]
    pub value: u8,
}

// The third revision changes the hygiene of the name while keeping its spelling.
#[cfg(bfail3)]
macro define($record:ident) {
    pub struct $record {
        pub value: u8,
    }
}

#[cfg(bfail3)]
define!(Record);

#[rustc_clean(cfg = "cpass2", loaded_from_disk = "typeck_root")]
pub fn read(record: Record) -> u8 {
    record.value //[bfail3]~ ERROR no field `value`
}

#[rustc_clean(cfg = "cpass2", loaded_from_disk = "typeck_root")]
pub fn make(value: u8) -> Record {
    Record { value } //[bfail3]~ ERROR has no field named `value`
}

#[rustc_clean(cfg = "cpass2", loaded_from_disk = "typeck_root")]
pub fn extract(record: Record) -> u8 {
    let Record { value, .. } = record; //[bfail3]~ ERROR does not have a field named `value`
    value
}
