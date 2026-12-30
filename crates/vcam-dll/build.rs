fn main() {
    println!("cargo:rerun-if-changed=exports.def");
    let def = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("exports.def");
    println!("cargo:rustc-cdylib-link-arg=/DEF:{}", def.display());
}
