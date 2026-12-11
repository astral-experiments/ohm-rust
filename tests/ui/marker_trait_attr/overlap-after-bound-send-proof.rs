#![feature(marker_trait_attr)]

// Proving Send for every lifetime must not make one of these
// overlapping marker impls preferable to the other.
trait A {}
trait B {}
impl A for u8 {}
impl B for u8 {}

#[marker]
trait Marker {}
impl<T: A> Marker for T where for<'a> &'a str: Send {}
impl<T: B> Marker for T where &'static str: Sync {}

fn require<T: Marker>() {}

fn main() {
    require::<u8>();
    //~^ ERROR type annotations needed
}
