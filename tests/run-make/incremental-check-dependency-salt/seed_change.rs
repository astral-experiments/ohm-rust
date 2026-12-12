use std::mem::{offset_of, size_of};

mod leaf;
use leaf::Leaf;

// Force the unchanged ABI of the field before checking the randomized parent.
pub fn width(_: [u8; size_of::<Leaf>()]) {}

type Parent = randomized::Nest<Leaf>;
const OFFSETS: [usize; 4] = [
    offset_of!(Parent, a),
    offset_of!(Parent, b),
    offset_of!(Parent, c),
    offset_of!(Parent, inner),
];

pub fn first(_: [u8; OFFSETS[0]]) {}

include!("verify.rs");
