//@ ignore-cross-compile

use run_make_support::{Rustc, rfs, rustc};

fn check(src: &str, cache: &str) -> Vec<u8> {
    rfs::write("dep.rs", src);
    rustc()
        .input("dep.rs")
        .edition("2024")
        .arg("-Zpublic-api-hash")
        .incremental(cache)
        .emit("metadata")
        .run();
    rustc().input("libdep.rmeta").arg("-Zls=public_hash").run().stdout()
}

fn reader() -> Rustc {
    let mut cmd = rustc();
    cmd.input("consumer.rs")
        .edition("2024")
        .extern_("dep", "libdep.rmeta")
        .emit("metadata")
        .incremental("reader")
        .arg("-Zpublic-api-hash")
        .arg("-Zincremental-verify-ich")
        .arg("-Zquery-dep-graph")
        .arg("-Zdump-dep-graph")
        .env("RUST_DEP_GRAPH", "reader-graph");
    cmd
}

// Prime the shared cache under a codegen output mode. The reader uses the
// same metadata-only supplier in both modes, so the external span dependency
// must not depend on the reader's output mode.
fn shared_reader(emit: &str) {
    rustc()
        .input("consumer.rs")
        .edition("2024")
        .crate_type("rlib")
        .extern_("dep", "libdep.rmeta")
        .emit(emit)
        .incremental("shared")
        .metadata("fixed")
        .env("CARGO_PKG_NAME", "consumer")
        .arg("-Zpublic-api-hash")
        .arg("-Zohm-shared-stages")
        .arg("-Zno-codegen")
        .arg("-Zincremental-verify-ich")
        .run();
}

fn main() {
    let original = rfs::read_to_string("dep.rs");
    let before = check(&original, "warm");
    reader().run();
    shared_reader("link");

    // The operand starts six columns earlier, and the closing brace moves up.
    let edited = original.replace("match discover(1)", "discover(1)").replace(
        "    {\n        Ok(n) => n,\n        Err(()) => return 0,\n    };",
        "        .unwrap_or_default();",
    );
    assert!(edited.contains(".unwrap_or_default()"));
    assert_eq!(before, check(&edited, "warm"));

    // Reading the layout for a const and the witnesses for Send must revalidate the
    // supplier's full metadata, even though its public fingerprint is unchanged.
    let consumer = rfs::read_to_string("consumer.rs")
        .replace("N > 0", "N != 0")
        .replace("require_send(dep::get());", "let fut = dep::get(); require_send(fut);");
    rfs::write("consumer.rs", consumer);
    shared_reader("metadata");
    reader().run();
    let graph = rfs::read_to_string("reader-graph.txt");
    for query in ["mir_coroutine_runtime_info", "mir_coroutine_witnesses"] {
        let edge = format!("{query} -> external_definition_span_input");
        assert!(graph.lines().any(|line| line == edge), "missing {edge}");
    }
    assert_eq!(before, check(&edited, "fresh"));

    // A different operand or a moved suspension point remains observable.
    assert_ne!(before, check(&edited.replace("discover(1)", "discover(2)"), "warm"));
    assert_ne!(before, check(&edited.replace("        .await", "    .await"), "warm"));
    assert_eq!(before, check(&original, "warm"));

    // Changing the type held across suspension must reach the caller.
    let changed = edited.replace("sync::Arc", "rc::Rc");
    assert_ne!(before, check(&changed, "warm"));
    reader().run_fail().assert_stderr_contains("cannot be sent between threads safely");
}
