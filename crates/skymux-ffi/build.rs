//! Names the Android library inside itself. Without a name, whatever links to it records the path
//! it had on the build machine, and Android then can't find it on the phone.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libskymux_ffi.so");
    }
}
