//! Compiles the maintainer's `wake` module only where its source file is present.
//! The public source tree does not carry it.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(internal)");
    println!("cargo:rerun-if-changed=src");
    if std::path::Path::new("src/wake.rs").exists() {
        println!("cargo:rustc-cfg=internal");
    }
}
