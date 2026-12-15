use up::Block;

#[inline(never)]
fn invoke_capture<F: FnOnce() -> u8>(f: F) -> u8 {
    f()
}

#[unsafe(no_mangle)]
pub fn captured(value: &dyn up::Methods) -> u8 {
    invoke_capture(move || value.last())
}

#[inline(never)]
#[unsafe(no_mangle)]
pub fn forward(value: &dyn up::Methods, enabled: bool) -> u8 {
    up::read_last(value, enabled)
}

#[inline(never)]
#[unsafe(no_mangle)]
pub fn select_tail(a: &Block, b: &Block, enabled: bool) -> u8 {
    if enabled { a.tail().wrapping_add(b.tail()) } else { 0 }
}

fn main() {
    let a = Block::new(42);
    let mut b = Block::new(43);
    assert_eq!(forward(&b, true), 43);
    assert_eq!(captured(&b), 43);
    assert!(!a.compare_blocks(&b));
    assert_eq!(select_tail(&a, &b, true), 85);
    assert_eq!(select_tail(&a, &b, false), 0);
    assert_eq!(up::c_tail(&a), 42);
    up::unrounded(&mut b, &up::Public(a), &Block::new(5).generic());
    assert_eq!(select_tail(&b, &b, true), 94);
    println!("{}", size_of::<Block>());
}
