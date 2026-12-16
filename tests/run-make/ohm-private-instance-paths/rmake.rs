//@ ignore-cross-compile

use run_make_support::{rfs, run, rustc};

fn compile(mode: &str, collect: bool, expected: u8) {
    // -Zquery-dep-graph (needed for rustc_clean) disables reuse of graph indices.
    // Observe whether collection runs, without comparing actual timings.
    let stderr = rustc()
        .input("main.rs")
        .incremental("inc")
        .cfg(mode)
        .arg("-Copt-level=0")
        .arg("-Zohm-incremental-mono-partitions")
        .arg("-Zincremental-verify-ich")
        .arg("-Ztime-passes")
        .run()
        .stderr_utf8();
    assert_eq!(stderr.contains("monomorphization_collector"), collect, "{stderr}");
    run("main").assert_stdout_equals(format!("{expected}\n"));
}

fn failing_constant() {
    // The edge set can stay unchanged even though a required constant now fails.
    rustc().input("constant.rs").incremental("warm").arg("-Zohm-incremental-mono-partitions").run();
    let fail = |cache: &str| {
        rustc()
            .input("constant.rs")
            .incremental(cache)
            .cfg("fail")
            .arg("-Zohm-incremental-mono-partitions")
            .run_fail()
            .stderr_utf8()
    };
    let clean = fail("cold");
    assert!(clean.contains("error[E0080]"));
    assert_eq!(fail("warm"), clean);
}

fn changed_size() {
    // Calling the same helper once more changes the result, the statement count and
    // the location of the derive, but preserves the edges. A larger edit crosses a bucket.
    let source = rfs::read_to_string("template.rs");
    for (n, collect) in [(66, true), (67, false), (84, true)] {
        rfs::write("count_calls.rs", source.replace("// calls", &"n = add(n);\n".repeat(n)));
        let stderr = rustc()
            .input("count_calls.rs")
            .incremental("sizes")
            .arg("-Copt-level=1")
            .arg("-Zohm-incremental-mono-partitions")
            .arg("-Zohm-stable-cgu-merging")
            .arg("-Zohm-split-large-cgus")
            .arg("-Zincremental-verify-ich")
            .arg("-Ztime-passes")
            .run()
            .stderr_utf8();
        assert_eq!(stderr.contains("monomorphization_collector"), collect, "{n}: {stderr}");
        run("count_calls").assert_stdout_equals(format!("Count({n})\n"));
    }
}

fn static_initializer() {
    for (text, collect, value) in [
        ("a", true, 1),
        ("longer", false, 1),
        ("+new", true, 2),
        ("+changed", false, 2),
        ("a", true, 1),
    ] {
        rfs::write("text", text);
        let stderr = rustc()
            .input("initializer.rs")
            .incremental("static")
            .arg("-Zohm-incremental-mono-partitions")
            .arg("-Zincremental-verify-ich")
            .arg("-Ztime-passes")
            .run()
            .stderr_utf8();
        assert_eq!(stderr.contains("monomorphization_collector"), collect, "{text}: {stderr}");
        run("initializer").assert_stdout_equals(format!("{text} {value}\n"));
    }

    // Newly failing static initializers must diagnose like a clean build.
    rfs::write("text", "");
    let fail = |dir: &str| {
        rustc()
            .input("initializer.rs")
            .incremental(dir)
            .arg("-Zohm-incremental-mono-partitions")
            .run_fail()
            .stderr_utf8()
    };
    let clean = fail("static_clean");
    assert!(clean.contains("error[E0080]"));
    assert_eq!(fail("static"), clean);
}

fn main() {
    static_initializer();
    compile("original", true, 7);
    compile("swap", false, 248);
    compile("original", false, 7);
    compile("remove", true, 2);
    failing_constant();
    changed_size();
}
