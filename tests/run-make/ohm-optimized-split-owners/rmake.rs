//@ only-x86_64-unknown-linux-gnu

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use run_make_support::{rfs, rustc};

fn fixture() {
    // 507 small modules, one large module, the root, a volatile unit and a fallback.
    // The unsplit crate fits below 512. Splitting the large module crosses that budget.
    let mut src = String::new();
    for i in 0..507 {
        writeln!(src, "pub mod tiny{i} {{ pub fn root() -> u64 {{ {i} }} }}").unwrap();
    }
    src.push_str("pub mod home { pub struct Token; }\n");
    src.push_str("pub fn make() -> home::Token { aux::identity(home::Token) }\n");
    rfs::write("aux.rs", "#[inline(never)] pub fn identity<T>(x: T) -> T { x }");
    rustc().input("aux.rs").crate_type("rlib").run();

    // Three more modules bring the ordinary placement to exactly 512 units.
    // Moving each identity instance to its local type would require three extra slots.
    let mut small = src.clone();
    for i in 0..3 {
        writeln!(small, "pub mod m{i} {{ pub struct T; pub fn f() -> T {{ aux::identity(T) }} }}")
            .unwrap();
    }
    rfs::write("fixture.rs", small);
    let ordinary = compile("small", &[]);
    assert_eq!(units(&ordinary), 512);
    assert!(ordinary[GENERIC].starts_with("aux."));
    assert_eq!(ordinary, compile("small", &["-Ccodegen-units=512"]));

    src.push_str("pub mod big {\n");
    for i in 0..64 {
        writeln!(src, "#[inline(never)] fn leaf{i}(x: u64) -> u64 {{ x }}").unwrap();
        writeln!(src, "pub struct Owner{i}(u64); impl Drop for Owner{i} {{").unwrap();
        src.push_str("fn drop(&mut self) {\n");
        src.push_str(&"self.0 = self.0.wrapping_mul(257).wrapping_add(3);\n".repeat(256));
        writeln!(src, "}} }} impl Owner{i} {{").unwrap();
        src.push_str("pub fn a(mut x: u64) -> u64 {\n");
        src.push_str(&"x = x.wrapping_mul(257).wrapping_add(3);\n".repeat(320));
        writeln!(src, "x }} pub fn b(x: u64) -> u64 {{ leaf{i}(x) }} }}").unwrap();
    }
    src.push_str("}\n");
    rfs::write("fixture.rs", src);
}

fn compile(case: &str, args: &[&str]) -> BTreeMap<String, String> {
    let listing = rustc()
        .input("fixture.rs")
        .edition("2024")
        .crate_type("rlib")
        .opt_level("1")
        .extern_("aux", "libaux.rlib")
        .incremental(case)
        .args(["-Cdebuginfo=line-tables-only", "-Clto=off", "-Zohm-stable-cgu-merging"])
        .args(["-Zhuman-readable-cgu-names", "-Zprint-mono-items"])
        .args(args)
        .env("RUSTC_FORCE_RUSTC_VERSION", case)
        .run()
        .stdout_utf8();
    listing
        .lines()
        .filter_map(|line| line.strip_prefix("MONO_ITEM fn ")?.split_once(" @@ "))
        .map(|(name, units)| (name.to_owned(), units.split_once('[').unwrap().0.to_owned()))
        .collect()
}

fn units(items: &BTreeMap<String, String>) -> usize {
    items.values().collect::<BTreeSet<_>>().len()
}

const GENERIC: &str = "aux::identity::<home::Token>";

fn shards(items: &BTreeMap<String, String>) -> [usize; 64] {
    assert!(units(items) > 512);
    assert!(items[GENERIC].ends_with("-home.volatile"));
    std::array::from_fn(|i| {
        let drop = &items[&format!("<big::Owner{i} as std::ops::Drop>::drop")];
        assert!(drop.ends_with("-fallback.cgu"), "{drop}");
        let owner = &items[&format!("big::Owner{i}::a")];
        assert_eq!(owner, &items[&format!("big::Owner{i}::b")]);
        assert_eq!(owner, &items[&format!("big::leaf{i}")]);
        owner.rsplit_once("-ohm-split-").unwrap().1.parse().unwrap()
    })
}

fn main() {
    fixture();
    let before = compile("before", &[]);
    let after = compile("after", &[]);
    // The compiler identity changes the unit name but must leave each owner on its shard.
    assert_ne!(before["make"], after["make"]);
    assert_eq!(shards(&before), shards(&after));

    let off = compile("off", &["-Zohm-split-large-cgus=no"]);
    assert!(units(&off) < 512);
    assert!(!off.values().any(|unit| unit.contains("-ohm-split-")));
    let limited = compile("limited", &["-Zohm-cgu-split-limit=2"]);
    let explicit = compile("explicit", &["-Ccodegen-units=512"]);
    assert_eq!(units(&limited), units(&off) + 1);
    assert!(units(&explicit) <= 512);
    for items in [&off, &limited, &explicit] {
        assert!(items[GENERIC].starts_with("aux."), "{}", items[GENERIC]);
    }

    // One destructor calls another via a private copy. They must stay in
    // the same LLVM unit, while an unrelated destructor can split away.
    let mut source = rfs::read_to_string("fixture.rs");
    source.push_str(
        r#"
        pub struct Wrapper;
        impl Drop for Wrapper {
            fn drop(&mut self) { release(); }
        }
        pub struct Child;
        impl Drop for Child {
            fn drop(&mut self) { std::hint::black_box(()); }
        }
        #[inline]
        fn release() { drop(Child); }
        pub struct Standalone;
        impl Drop for Standalone {
            fn drop(&mut self) { std::hint::black_box(()); }
        }
        pub fn run() {
            struct Nested;
            impl Drop for Nested {
                fn drop(&mut self) { std::hint::black_box(()); }
            }
            drop(Standalone);
            drop(Nested);
        }
    "#,
    );
    // Distinct callers specialize the same function with their own closures.
    // Editing one caller should not invalidate all of the specializations.
    source.push_str("#[inline(never)] fn invoke<F: Fn(u64) -> u64>(f: F, mut x: u64) -> u64 {");
    source.push_str(&"x = x.wrapping_mul(257).wrapping_add(3);\n".repeat(96));
    source.push_str("f(x) }\npub mod callers {\n");
    for i in 0..64 {
        writeln!(source, "pub fn call{i}() -> u64 {{ super::invoke(|x| x, {i}) }}").unwrap();
    }
    source.push_str("}\n");
    rfs::write("fixture.rs", source);
    let groups = compile("groups", &[]);
    let callbacks = groups.iter().filter(|(name, _)| name.starts_with("invoke::<"));
    assert_eq!(callbacks.clone().count(), 64);
    assert!(callbacks.map(|(_, unit)| unit).collect::<BTreeSet<_>>().len() > 1);
    let root = &groups["<Wrapper as std::ops::Drop>::drop"];
    assert_eq!(root, &groups["<Child as std::ops::Drop>::drop"]);
    assert_ne!(root, &groups["<big::Owner1 as std::ops::Drop>::drop"]);
    // These independent destructors have the same size. Changing the nested
    // type shouldn't invalidate the unit containing the module-level type.
    let nested = &groups["<run::Nested as std::ops::Drop>::drop"];
    assert_ne!(nested, &groups["<Standalone as std::ops::Drop>::drop"]);
    assert_eq!(nested, &groups["std::ptr::drop_glue::<run::Nested> - shim(Some(run::Nested))"]);

    // This crate fits within the ordinary budget. Two disconnected instances
    // share a local type, one nested inside an upstream container. Only the
    // instance with no nominal type argument should stay in the default unit.
    let body = "x = x.wrapping_mul(257).wrapping_add(3);\n".repeat(1600);
    let source = format!(
        r#"
        pub struct Token;
        #[inline(never)]
        fn family<T>(mut x: u64) -> u64 {{
            {body}
            x + std::mem::size_of::<T>() as u64
        }}
        pub fn start(x: u64) -> (u64, u64, u64) {{
            (family::<Token>(x), family::<Option<Token>>(x), family::<u8>(x))
        }}
    "#,
    );
    rfs::write("fixture.rs", source);
    let families = compile("families", &[]);
    let plain = &families["family::<u8>"];
    let local = &families["family::<Token>"];
    assert_eq!(local, &families["family::<std::option::Option<Token>>"]);
    assert_ne!(local, plain);
    let explicit = compile("family_limit", &["-Ccodegen-units=512"]);
    assert_eq!(explicit["family::<u8>"], explicit["family::<Token>"]);
}
