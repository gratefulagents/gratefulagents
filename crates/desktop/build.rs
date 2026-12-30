fn main() {
    println!("cargo::rerun-if-changed=src/mac_window.m");

    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("src/mac_window.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("mac_window");

        for framework in ["AppKit", "ApplicationServices", "Carbon", "ImageIO"] {
            println!("cargo::rustc-link-lib=framework={framework}");
        }
        // The app also runs on macOS 12.0, before ScreenCaptureKit shipped.
        println!("cargo::rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
}
