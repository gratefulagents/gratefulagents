fn main() {
    println!("cargo::rerun-if-changed=src/mac_window.m");
    println!("cargo::rerun-if-changed=src/mac_window.h");

    // The release build runs on Linux but targets macOS.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    cc::Build::new()
        .file("src/mac_window.m")
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .compile("mac_window");

    // Only weak imports refer to ScreenCaptureKit, so macOS 12.0 can still launch.
    for framework in [
        "AppKit",
        "ApplicationServices",
        "Carbon",
        "ImageIO",
        "ScreenCaptureKit",
    ] {
        println!("cargo::rustc-link-lib=framework={framework}");
    }
}
