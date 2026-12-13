//@ needs-target-std
//
// A dependency's `extra_filename` is only a hint for locating it on disk, not
// part of its identity: the crate loader treats two libraries with equal SVHs
// as the same crate. Verifies that changing the `extra_filename` of a
// dependency does not change the crate hash of its dependents.
// See https://github.com/rust-lang/rust/issues/94878 and PR #154724.

use run_make_support::{diff, rfs, rustc};

fn build_a(dir: &str, extra_filename: &str) -> String {
    // Build `a` into `dir` under the given `-C extra-filename`, and return the
    // path of the rlib it produced.
    let mut cmd = rustc();
    cmd.input("a.rs").crate_name("a").crate_type("rlib").out_dir(dir);
    if !extra_filename.is_empty() {
        cmd.arg(format!("-Cextra-filename={extra_filename}"));
    }
    cmd.run();
    format!("{dir}/liba{extra_filename}.rlib")
}

fn build_b(dir: &str, a_rlib: &str) -> String {
    // Build `b` against the given build of `a`, then dump `b`'s SVH. Every
    // build of `b` is invoked identically; only which `a` it links differs.
    rustc()
        .input("b.rs")
        .crate_name("b")
        .crate_type("rlib")
        .extern_("a", a_rlib)
        .out_dir(dir)
        .run();
    svh(&format!("{dir}/libb.rlib"))
}

fn svh(rlib: &str) -> String {
    // Only the `hash` line of the `-Zls=root` dump. The rest of the dump lists
    // the dependencies, and their `extra_filename`s are exactly what varies
    // here, so comparing it whole would differ for uninteresting reasons.
    let dump = rustc().arg("-Zls=root").input(rlib).run().stdout_utf8();
    dump.lines()
        .find(|line| line.starts_with("hash "))
        .expect("`-Zls=root` printed no `hash` line")
        .to_owned()
}

fn main() {
    rfs::create_dir("a-one");
    rfs::create_dir("a-two");
    rfs::create_dir("a-here");
    rfs::create_dir("a-there");
    rfs::create_dir("b-one");
    rfs::create_dir("b-two");
    rfs::create_dir("b-here");
    rfs::create_dir("b-there");
    rfs::create_dir("b-one-again");

    // Two builds of `a` from byte-identical sources, differing only in
    // `-C extra-filename`.
    let a_one = build_a("a-one", "-one");
    let a_two = build_a("a-two", "-two");

    // A crate's own `extra_filename` is already excluded from its own SVH, so
    // the two builds of `a` must hash identically. Without this the rest of
    // the test would prove nothing, because `b` would be entitled to change
    // on account of `a` having changed.
    let a_one_svh = svh(&a_one);
    diff().expected_text("a-one", &a_one_svh).actual_text("a-two", svh(&a_two)).run();

    // The property under test: `a`'s `extra_filename` must not reach `b`'s SVH.
    let b_one = build_b("b-one", &a_one);
    let b_two = build_b("b-two", &a_two);
    diff().expected_text("b-one", &b_one).actual_text("b-two", b_two).run();

    // Those two builds also read `a` from different directories, so pin that a
    // dependency's *path* does not move `b`'s SVH either. This is what makes
    // the comparison above attributable to `extra_filename`.
    let a_here = build_a("a-here", "");
    let a_there = build_a("a-there", "");
    let b_here = build_b("b-here", &a_here);
    let b_there = build_b("b-there", &a_there);
    diff().expected_text("b-here", &b_here).actual_text("b-there", b_there).run();

    // Sanity: rebuilding `b` against the original `a` reproduces its SVH, so
    // the comparisons above are not passing by accident of metadata encoding
    // being non-deterministic.
    let b_one_again = build_b("b-one-again", &a_one);
    diff().expected_text("b-one", &b_one).actual_text("b-one-again", b_one_again).run();

    // Resolve the same crate transitively through b and directly through an alias.
    // A suffix longer than a Cargo hash must survive the unhashed root intact.
    rfs::create_dir("long");
    let suffix = "-longer-than-a-cargo-hash";
    let a = build_a("long", suffix);
    build_b("long", &a);
    rustc().arg("-Zls=root").input("long/libb.rlib").run().assert_stdout_contains(suffix);
    rustc()
        .input("c.rs")
        .crate_type("rlib")
        .extern_("b", "long/libb.rlib")
        .extern_("renamed", &a)
        .arg("-Ldependency=long")
        .run();

    // The sole candidate matching the filename hint has the wrong crate hash.
    // Reject it and find the original artifact under its new name.
    rfs::rename(&a, "long/liba-moved.rlib");
    rustc()
        .input("a.rs")
        .crate_type("rlib")
        .arg("-Cmetadata=different")
        .arg(format!("-Cextra-filename={suffix}"))
        .out_dir("long")
        .run();
    rfs::write("check.rs", "extern crate b; pub fn check() { b::make(); }");
    rustc()
        .input("check.rs")
        .crate_type("rlib")
        .extern_("b", "long/libb.rlib")
        .arg("-Ldependency=long")
        .run();

    // With no implicit imports, all language items come from crates marked
    // used through b. Reaching core by several routes must still mark it.
    rfs::write(
        "via_b.rs",
        "#![feature(no_core)] #![no_core] extern crate b; pub fn f() -> u32 { b::g() }",
    );
    rustc()
        .input("via_b.rs")
        .crate_type("rlib")
        .extern_("b", "long/libb.rlib")
        .arg("-Ldependency=long")
        .run();

    // The loader sees two ASCII aliases for the same non-ASCII metadata name.
    // They must name one crate, including for a macro's $crate references.
    rfs::write(
        "named.rs",
        "pub struct S; #[macro_export] macro_rules! token { () => { $crate::S } }",
    );
    rustc().input("named.rs").crate_name("ñ").crate_type("rlib").output("libnamed.rlib").run();
    rfs::write(
        "aliases.rs",
        "extern crate x; extern crate y; pub fn make() -> y::S { x::token!() }",
    );
    rustc()
        .input("aliases.rs")
        .crate_type("rlib")
        .extern_("x", "libnamed.rlib")
        .extern_("y", "libnamed.rlib")
        .run();

    // Even after x loads the crate, the same name requested transitively
    // through aliases must trigger the usual diagnostic.
    rfs::write("reject.rs", "extern crate x; extern crate aliases;");
    rustc()
        .input("reject.rs")
        .crate_type("rlib")
        .extern_("x", "libnamed.rlib")
        .extern_("aliases", "libaliases.rlib")
        .run_fail()
        .assert_stderr_contains("cannot load a crate with a non-ascii name `ñ`");
}
