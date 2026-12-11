#![crate_type = "lib"]
#![feature(auto_traits)]

struct S;
auto trait Trusted {}
impl Trusted for &'static S {}

trait Has {
    type Item;
}
impl Has for S {
    type Item = &'static S;
}

trait Outer {}
impl<T: Has> Outer for T where T::Item: Trusted {}

fn need_outer<T: Outer>() {}
fn need<T: Trusted>() {}
fn need_all<T>() where for<'a> &'a T: Trusted {}

pub fn check<'a>() {
    // Normalizing S::Item creates the nested obligation &'static S: Trusted.
    need_outer::<S>();
    need::<&'a S>();
    //~^ ERROR lifetime may not live long enough
    need_all::<S>();
    //~^ ERROR implementation of `Trusted` is not general enough
}
