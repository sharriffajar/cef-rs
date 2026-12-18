fn main() {
    // Emit DT_RUNPATH ($ORIGIN) exclusively for cef-rs-worker on Linux so it survives CI RUSTFLAGS
    // while remaining overridable by LD_LIBRARY_PATH=<cef_dir> when launched via --cef-dir.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,--enable-new-dtags,-rpath,$ORIGIN");
    }
}
