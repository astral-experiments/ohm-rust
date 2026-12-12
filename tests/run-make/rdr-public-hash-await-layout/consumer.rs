fn require_send(_: impl Send) {}

const fn future_size<F>(_: fn() -> F) -> usize {
    std::mem::size_of::<F>()
}

fn main() {
    const N: usize = future_size(dep::get);
    assert!(N > 0);
    require_send(dep::get());
}
