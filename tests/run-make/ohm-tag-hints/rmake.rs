//@ only-x86_64-unknown-linux-gnu

// A downstream crate forwarding the tag through functions and memory should
// keep its LLVM hints when the upstream crate adds a variant.
use run_make_support::{rfs, run, rustc};

fn check(revision: &str, relink: bool, latest: &str, upper: u8) {
    let compiler = || {
        let mut cmd = rustc();
        cmd.edition("2024")
            .args(["-Zpublic-api-hash", "-Zincremental-verify-ich", "-Clto=off"])
            .opt_level("1")
            .debuginfo("line-tables-only")
            .codegen_units(1)
            .incremental("incr");
        if relink {
            cmd.arg("-Zohm-check-relink-inputs");
        }
        cmd
    };

    let mut upstream = compiler();
    upstream.cfg(revision);
    upstream.input("variants.rs").crate_type("rlib").run();
    let mut downstream = compiler();
    downstream.input("down.rs").extern_("variants", "libvariants.rlib").emit("link,llvm-ir").run();
    assert_eq!(run("down").stdout_utf8().trim(), latest);

    let ir = rfs::read_to_string("down.ll");
    let forward = ir.lines().find(|l| l.starts_with("define ") && l.contains("@forward(")).unwrap();
    assert_eq!(forward.matches(&format!("range(i8 0, {upper})")).count(), 2, "{forward}");

    // Check the wrapped range on the load in read, not just the function attributes.
    let (_, body) = ir.split_once(&format!("range(i8 -1, {upper}) i8 @read(")).unwrap();
    let load = body.lines().find(|l| l.contains("load i8,")).unwrap();
    let (_, id) = load.split_once("!range !").unwrap();
    let id = id.split(|c: char| !c.is_ascii_digit()).next().unwrap();
    assert!(ir.contains(&format!("!{id} = !{{i8 -1, i8 {upper}}}")), "{load}");
}

fn main() {
    check("original", true, "32", 36);
    check("added", true, "33", 36);
    check("crossed", true, "36", 40);
    check("added", false, "33", 34);
}
