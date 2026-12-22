//! Prints what this Mac's interrupt controller looks like.
fn main() {
    println!("{:#x?}", perp_hv::gic_info());
}
