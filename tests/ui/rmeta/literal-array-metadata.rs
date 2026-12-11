//@ aux-build:literal_array_aux.rs
//@ check-pass
//@ edition:2021

// Read both a private table through const fn MIR and a public table through an alias.
// The dependency provides metadata only.
extern crate literal_array_aux;

use literal_array_aux::{index, ROWS};

const COPY: [(u8, &[u8], &str); 128] = ROWS;
static LAST: &str = COPY[index(127)].2;
const _: [u8; index(9)] = [0; 9];
const _: () = {
    assert!(COPY[index(65)].0 == 65);
    assert!(COPY[0].1[2] == b'g');
    assert!(LAST.as_bytes()[0] == b'n');
};

fn main() {}
