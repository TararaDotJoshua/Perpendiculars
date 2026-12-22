//! The graphics libraries are next to the folder of the program.

fn main() {
    for folder in ["graphics", "../../../Resources/graphics"] {
        println!("cargo::rustc-link-arg-bins=-Wl,-rpath,@executable_path/../{folder}");
    }
    println!("cargo::rerun-if-changed=build.rs");
}
