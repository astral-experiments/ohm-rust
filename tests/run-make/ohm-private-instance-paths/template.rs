#[inline(never)]
fn add(n: u32) -> u32 {
    std::hint::black_box(n + 1)
}

#[inline(never)]
fn count() -> u32 {
    let mut n = 0;
    // calls
    n
}

#[derive(Debug)]
struct Count(u32);

fn main() {
    println!("{:?}", Count(count()));
}
