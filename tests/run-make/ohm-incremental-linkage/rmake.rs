//@ only-x86_64-unknown-linux-gnu
//@ ignore-cross-compile
// Reason: the test executes the generated binary.

use std::collections::BTreeSet;
use std::fmt::Write;

use run_make_support::{rfs, run, rustc};

fn compile(explicit: bool) -> BTreeSet<String> {
    let mut cmd = rustc();
    cmd.input("main.rs")
        .edition("2024")
        .opt_level("1")
        .extern_("aux", "libaux.rlib")
        .incremental("incr")
        .args(["-Cdebuginfo=line-tables-only", "-Clto=off", "-Zohm-stable-cgu-merging"])
        .args(["-Zohm-incremental-mono-partitions", "-Zprint-mono-items"]);
    if explicit {
        cmd.codegen_units(512);
    }
    let output = cmd.run();
    run("main");
    output.stdout_utf8().lines().map(str::to_owned).collect()
}

fn main() {
    // Moving only one of these two instances away from aux leaves an
    // unresolved reference. Test both the caller and the callee moving.
    rfs::write(
        "aux.rs",
        r#"
        #![feature(linkage)]
        pub trait HasTarget { type Target; }
        #[inline(never)] #[linkage = "internal"]
        fn read<T>(x: usize) -> usize { x + std::mem::size_of::<T>() }
        #[inline(never)]
        pub fn call<U: HasTarget>(x: usize) -> usize { read::<U::Target>(x) }
        #[inline(never)]
        pub fn identity<T>(x: T) -> T { x }
    "#,
    );
    rustc().input("aux.rs").crate_type("rlib").run();

    let mut src = String::from(
        r#"
        #![feature(linkage)]
        struct Token([u8; 15]);
        impl aux::HasTarget for &Token { type Target = Token; }
        impl aux::HasTarget for Token { type Target = &'static Token; }
    "#,
    );
    // Exercise the merge cap as well as placement.
    for i in 0..517 {
        writeln!(src, "pub mod m{i} {{ #[unsafe(no_mangle)] pub fn f{i}() {{}} }}").unwrap();
    }
    for body in [
        r#"fn main() {
            let x = std::hint::black_box(1);
            assert_eq!(aux::call::<&Token>(x), 16);
            assert_eq!(aux::call::<Token>(x), 9);
        }"#,
        r#"#[linkage = "internal"] #[inline(never)] fn local() -> u8 { 7 }
        fn main() { assert_eq!(aux::identity(Token([local(); 15])).0[0], 7); }"#,
        r#"std::arch::global_asm!("");
        fn main() { assert_eq!(aux::identity(Token([5; 15])).0[0], 5); }"#,
    ] {
        rfs::write("main.rs", format!("{src}{body}"));
        let ordinary = compile(true);
        assert!(ordinary.len() > 512);
        assert_eq!(ordinary, compile(false));
    }
}
