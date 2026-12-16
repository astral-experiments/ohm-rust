//@ only-x86_64-unknown-linux-gnu
//@ ignore-cross-compile
// Reason: the test executes the generated binary.

use std::fmt::Write;

use run_make_support::{rfs, run, rustc};

fn main() {
    let mut src = String::from(
        r#"
        #![feature(rustc_attrs)]
        #![allow(internal_features)]
        #![rustc_partition_reused(module = "catalog-rules", cfg = "updated")]
        "#,
    );
    // Use the wide incremental partitioning policy.
    for i in 0..512 {
        writeln!(src, "pub mod m{i} {{ pub fn f() {{}} }}").unwrap();
    }
    src.push_str("pub mod rules {\n");
    // Many descriptors, used both by the registration code and by a different unit.
    for i in 0..64 {
        writeln!(src, r#"pub static TEXT{i}: &str = include_str!("text");"#).unwrap();
    }
    src.push_str("pub fn register(f: fn(&str)) {\n");
    for i in 0..64 {
        // Make the surrounding code substantial enough to warrant its own unit.
        for _ in 0..64 {
            writeln!(src, "f(TEXT{i});").unwrap();
        }
    }
    src.push_str("} }\npub fn texts() -> [&'static str; 64] { [\n");
    for i in 0..64 {
        writeln!(src, "rules::TEXT{i},").unwrap();
    }
    src.push_str("] }\n");
    rfs::write("catalog.rs", src);
    rfs::write(
        "main.rs",
        r#"
        fn main() {
            assert_eq!(catalog::texts(), ["updated"; 64]);
            catalog::rules::register(|text| assert_eq!(text, "updated"));
        }
        "#,
    );

    for revision in ["original", "updated"] {
        rfs::write("text", revision);
        rustc()
            .input("catalog.rs")
            .crate_type("rlib")
            .opt_level("1")
            .incremental("inc")
            .cfg(revision)
            .args(["-Cdebuginfo=line-tables-only", "-Clto=off", "-Zohm-stable-cgu-merging"])
            .args(["-Zquery-dep-graph", "-Zincremental-verify-ich"])
            .run();
    }
    rustc().input("main.rs").extern_("catalog", "libcatalog.rlib").run();
    run("main");
}
