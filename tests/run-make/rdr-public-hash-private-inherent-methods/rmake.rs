//@ needs-target-std

use run_make_support::{rfs, rustc};

fn check(visibility: &str, argument: &str, padding: &str) -> String {
    rfs::write(
        "dep.rs",
        format!(
            "#![allow(dead_code)]\n\
             mod detail;\n\
             pub struct Renderer;\n\
             impl Renderer {{ pub fn len(&self) -> usize {{ 1 }} }}\n\
             impl Renderer {{\n\
                 fn parts(&self) -> detail::Parts {{ detail::Parts {{ width: 1 }} }}\n\
                 {visibility} fn is_empty(&self{argument}) -> bool {{ false }}\n\
             }}"
        ),
    );
    rfs::write("detail.rs", format!("{padding}pub(crate) struct Parts {{ pub width: u32 }}"));
    public_hash()
}

fn public_hash() -> String {
    rustc()
        .input("dep.rs")
        .edition("2024")
        .crate_type("rlib")
        .incremental("incremental")
        .arg("-Zpublic-api-hash")
        .emit("metadata")
        .run();
    rustc().input("libdep.rmeta").arg("-Zls=public_hash").run().stdout_utf8()
}

fn main() {
    // Moving a private result type does not change any method declaration.
    let original = check("", ", _: u8", "");
    assert_eq!(original, check("", ", _: u8", "\n"));

    // Lints such as clippy::len_zero can inspect even inaccessible methods.
    // Retain the signature (including when its source length stays the same).
    assert_ne!(original, check("", ", _: i8", "\n"));
    let private = check("", "", "\n");
    assert_ne!(original, private);

    // A block with even one accessible method keeps all its ordinary edges.
    let public = check("pub", "", "\n");
    assert_ne!(private, public);
    assert_ne!(public, check("pub", "", ""));
    rfs::write("reader.rs", "pub fn test(a: dep::Renderer) -> bool { a.is_empty() }");
    let reader = || {
        let mut cmd = rustc();
        cmd.input("reader.rs")
            .edition("2024")
            .crate_type("rlib")
            .emit("metadata")
            .extern_("dep", "libdep.rmeta");
        cmd
    };
    reader().run();
    assert_eq!(private, check("", "", ""));
    reader().run_fail().assert_stderr_contains("private");

    // The opaque type has the same identity after these same-width edits.
    // Keep the bounds that describe the output visible to downstream lints.
    let opaque = |method: &str| {
        rfs::write("dep.rs", format!("pub struct Renderer; impl Renderer {{ {method} }}"));
        public_hash()
    };
    assert_ne!(opaque("async fn parts() -> u8 { 0 }"), opaque("async fn parts() -> i8 { 0 }"));
    assert_ne!(
        opaque("fn parts() -> impl Iterator<Item = u8> { std::iter::empty() }"),
        opaque("fn parts() -> impl Iterator<Item = i8> { std::iter::empty() }"),
    );
}
