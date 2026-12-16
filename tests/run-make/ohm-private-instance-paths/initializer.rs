fn value<const N: u8>() -> u8 {
    N
}

// Change the bytes, then change which specialization is reachable via the pointer.
// The static's type and the code reading it stay the same.
static ENTRY: (&str, fn() -> u8) = {
    let text = include_str!("text");
    let f: fn() -> u8 = if text.as_bytes()[0] == b'+' { value::<2> } else { value::<1> };
    (text, f)
};

fn main() {
    println!("{} {}", ENTRY.0, ENTRY.1());
}
