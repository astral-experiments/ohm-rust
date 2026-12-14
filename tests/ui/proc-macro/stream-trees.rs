//@ revisions: same cross
//@[cross] compile-flags: -Zproc-macro-execution-strategy=cross-thread
//@ check-pass
//@ proc-macro: stream-trees.rs

extern crate stream_trees;
stream_trees::many!();
const _: () = assert!(stream_trees::build!(3) == 1);
fn main() {}
