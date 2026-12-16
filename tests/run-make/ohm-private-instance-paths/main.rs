// Neither edited generic is a collection root. The path through the static survives
// two edits, even though one edge moves and the instantiated code must be regenerated.
#[cfg(not(remove))]
static ENTRY: fn() -> u8 = combine::<8>;
#[cfg(remove)]
static ENTRY: fn() -> u8 = second::<8>;

fn combine<const N: u8>() -> u8 {
    #[cfg(not(swap))]
    {
        first::<N>().wrapping_sub(second::<N>())
    }
    #[cfg(swap)]
    {
        second::<N>().wrapping_sub(first::<N>())
    }
}

fn first<const N: u8>() -> u8 {
    // The final edit removes the only path to this instance.
    #[cfg(remove)]
    let _ = const { assert!(N != 8) };
    N.wrapping_add(if cfg!(swap) { 2 } else { 1 })
}

fn second<const N: u8>() -> u8 {
    2
}

fn main() {
    println!("{}", ENTRY());
}
