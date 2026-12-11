#![crate_type = "lib"]
#![feature(marker_trait_attr)]

// Both bounds on &'static S hold. Using either proof to pick a marker
// impl for T would let get type check, then leave an ambiguous obligation
// when codegen erases the lifetime in get::<&'static ()>.
type S = u8;
trait A {}
trait B {}
impl A for &() {}
impl B for &() {}

#[marker]
trait Marker {}
impl<T: A> Marker for T where &'static S: Send {}
impl<T: B> Marker for T where &'static S: Sync {}

trait Outer {
    const X: u8;
}
impl<T: Marker> Outer for T {
    const X: u8 = 42;
}

const fn get<T: A + B>() -> u8 {
    <T as Outer>::X
    //~^ ERROR type annotations needed
}

pub static VAL: u8 = get::<&'static ()>();
