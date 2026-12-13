//@ only-x86_64-unknown-linux-gnu
//@ revisions: shared lines debug disabled pass llvm coverage asan profile no_import trait_import
//@ compile-flags: -Copt-level=0 -Ccodegen-units=1 -Clto=off -Cembed-bitcode=no
//@ compile-flags: -Zohm-shared-stages -Zpublic-api-hash -Zohm-check-relink-inputs
//@ compile-flags: -Zcodegen-source-order=no -Cdebug-assertions=yes -Coverflow-checks=yes
//@[lines] compile-flags: -Cdebuginfo=line-tables-only
//@[debug] compile-flags: -Cdebuginfo=2
//@[disabled] compile-flags: -Zllvm-module-flag=ohm.proc-macro-helper:u32:0:max
//@[pass] compile-flags: -Cpasses=verify
//@[llvm] compile-flags: -Cllvm-args=-inline-threshold=1
//@[asan] compile-flags: -Zsanitizer=address
//@[profile] compile-flags: -Zdebuginfo-for-profiling
//@[coverage] compile-flags: -Cinstrument-coverage -Zno-profiler-runtime

// Source-order emission normally requested by codegen tests disables shared stages.
#![crate_type = "rlib"]

extern crate proc_macro;

#[cfg(not(any(no_import, trait_import)))]
#[no_mangle]
pub fn available() -> bool {
    proc_macro::is_available()
}

#[cfg(trait_import)]
#[no_mangle]
pub fn format(
    stream: &proc_macro::TokenStream,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    std::fmt::Display::fmt(stream, f)
}

fn increment(x: u32) -> u32 {
    x.wrapping_add(1)
}

// CHECK-LABEL: define {{.*}}@apply(
// shared-NOT: call
// shared: add i32
// lines-NOT: call
// lines: add i32 {{.*}}!dbg
// debug: call {{.*}}increment
// disabled: call {{.*}}increment
// pass: call {{.*}}increment
// llvm: call {{.*}}increment
// asan: call {{.*}}increment
// profile: call {{.*}}increment
// coverage: call {{.*}}increment
// no_import: call {{.*}}increment
// trait_import: call {{.*}}increment
// CHECK: ret i32
#[no_mangle]
pub fn apply(x: u32) -> u32 {
    increment(x)
}

// Both the debug assertion and arithmetic overflow checks stay enabled.
// shared-LABEL: define {{.*}}@checked(
// shared-DAG: call {{.*}}panicking{{.*}}panic(
// shared-DAG: call {{.*}}panic_const_add_overflow
#[no_mangle]
pub fn checked(x: u32, y: u32) -> u32 {
    debug_assert!(x != y);
    x + y
}

// Shared helpers can unroll short byte scans. The size-oriented pipeline
// for explicit helpers keeps this loop.
#[cfg(shared)]
// shared-LABEL: define {{.*}}@scan(
// shared-NOT: br
// shared: ret i8
// shared-NOT: optsize
#[no_mangle]
pub fn scan(input: &[u8; 8]) -> u8 {
    let mut sum = 0u8;
    for i in 0..8 {
        sum = sum.wrapping_add(input[i]);
    }
    sum
}
