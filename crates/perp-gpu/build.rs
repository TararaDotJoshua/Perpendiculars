//! Tests find the graphics libraries in the same place as the finished programs.

fn main() {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/graphics");
    println!("cargo::rustc-link-arg-tests=-Wl,-rpath,{folder}");
    println!("cargo::rerun-if-changed=build.rs");
}
