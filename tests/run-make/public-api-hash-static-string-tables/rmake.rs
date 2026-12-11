//@ needs-target-std

// Start with per-item hashes, as Cargo does on an initial check. Reuse the
// static in full-hash checks, including after its location in the rmeta moves.
// Finally expose it through a const fn and make a downstream crate read it.

use run_make_support::{rfs, rustc};

fn table(letter: char) {
    let mut source = String::from("pub(super) static TABLE: &[(&str, &str)] = &[\n");
    for i in 0..160 {
        source.push_str(&format!("    (\"key{i}\", \"\\u{{{:x}}}{i}\"),\n", letter as u32));
    }
    source.push_str("];\n");
    rfs::write("data.rs", source);
}

fn check(revision: u32, changed: bool, reader: bool) {
    let padding = if revision == 2 { "a".repeat(20000) } else { String::new() };
    let qualifier = if reader { "const " } else { "" };
    rfs::write(
        "bank.rs",
        format!(
            "mod data;\n#[doc = \"{padding}\"] pub const REV: u32 = {revision};\n\
             pub {qualifier}fn get() -> &'static str {{ data::TABLE[123].1 }}"
        ),
    );
    let mut cmd = rustc();
    cmd.input("bank.rs")
        .edition("2024")
        .crate_type("rlib")
        .emit("metadata")
        .incremental("incremental")
        .arg("-Zohm-shared-stages")
        .arg("-Zpublic-api-hash")
        .arg("-Zchecksum-hash-algorithm=blake3")
        .env("RUSTC_LOG", "ohm_module_syntax=info,ohm_metadata_reuse=info");
    if revision != 0 {
        cmd.arg("-Zohm-prefer-full-crate-hash");
    }
    let log = cmd.run().stderr_utf8();
    assert_eq!(log.contains("packed literal string table"), changed, "{log}");
    assert_eq!(log.contains("reused parsed module"), !changed, "{log}");
    assert_eq!(log.contains("reusing a static allocation graph"), !changed && !reader, "{log}");
}

fn consume(expected: char) {
    rfs::write(
        "reader.rs",
        format!("const _: () = assert!(bank::get().as_bytes()[0] == b'{expected}');"),
    );
    rustc()
        .input("reader.rs")
        .edition("2024")
        .crate_type("rlib")
        .emit("metadata")
        .extern_("bank", "libbank.rmeta")
        .run();
}

fn main() {
    table('A');
    check(0, true, false);
    check(1, false, false);
    check(2, false, false);
    table('B');
    check(3, true, false);
    check(4, false, false);
    check(5, false, true);
    consume('B');
    table('C');
    check(6, true, true);
    consume('C');
}
