//@ revisions: bpass1 bpass2 bfail3
//@ edition: 2021
//@ compile-flags: -Zquery-dep-graph -Zthreads=1

#![feature(rustc_attrs)]
#![allow(internal_features)]
#![crate_type = "lib"]

pub enum Policy {
    Text(&'static str),
    #[cfg(bpass2)]
    Number(u64),
    #[cfg(bfail3)]
    Pointer(*const ()),
}

pub struct Error(pub Policy);

impl From<&'static str> for Error {
    fn from(text: &'static str) -> Self {
        Self(Policy::Text(text))
    }
}

pub struct Report<T>(pub T);

// From<&'static str> makes the conversion depend on a lifetime. An answer
// modulo regions can be reused, but callers still have to prove the bounds.
impl<T: Send + Sync + From<&'static str>> From<T> for Report<T> {
    fn from(error: T) -> Self {
        Self(error)
    }
}

// Each async body has its own typing mode. Both need the same conversion.
pub async fn first(input: Result<(), Error>) -> Result<(), Report<Error>> {
    input?;
    //[bfail3]~^ ERROR `*const (): Send` is not satisfied
    //[bfail3]~| ERROR `*const (): Sync` is not satisfied
    Ok(())
}

// Reuse the second caller's type check only if the conversion still works.
#[rustc_clean(cfg = "bpass2", loaded_from_disk = "typeck_root")]
pub async fn second(input: Result<(), Error>) -> Result<(), Report<Error>> {
    input?;
    //[bfail3]~^ ERROR `*const (): Send` is not satisfied
    //[bfail3]~| ERROR `*const (): Sync` is not satisfied
    Ok(())
}
