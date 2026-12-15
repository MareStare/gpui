#![allow(clippy::disallowed_methods, reason = "build scripts are exempt")]

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    // The headless renderer draws the tests, the benchmarks and the headless apps. The web has
    // no headless renderer.
    println!("cargo::rustc-check-cfg=cfg(headless_renderer)");
    let feature = |name: &str| std::env::var_os(format!("CARGO_FEATURE_{name}")).is_some();
    let wasm = std::env::var("CARGO_CFG_TARGET_FAMILY")
        .unwrap_or_default()
        .split(',')
        .any(|family| family == "wasm");
    if !wasm && (feature("TEST_SUPPORT") || feature("BENCH_SUPPORT") || feature("HEADLESS")) {
        println!("cargo::rustc-cfg=headless_renderer");
    }
}
