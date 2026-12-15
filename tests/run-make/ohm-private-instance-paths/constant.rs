struct Value<const N: u8>;

impl<const N: u8> Value<N> {
    #[cfg(not(fail))]
    const VALUE: u8 = N;
    #[cfg(fail)]
    const VALUE: u8 = 1 / N;
}

fn private<const N: u8>() -> u8 {
    Value::<N>::VALUE
}

static ENTRY: fn() -> u8 = private::<0>;

fn main() {
    println!("{}", ENTRY());
}
