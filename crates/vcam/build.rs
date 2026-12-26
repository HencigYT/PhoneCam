fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc") {
        // COM entry points in an import library nobody links to: harmless.
        println!("cargo::rustc-link-arg-cdylib=/IGNORE:4104");
    }
}
