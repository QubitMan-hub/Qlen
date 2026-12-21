fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(target_os = "macos")]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
            println!("cargo:rerun-if-changed=src/mac/sck_bridge.m");
            cc::Build::new()
                .file("src/mac/sck_bridge.m")
                .flag("-fobjc-arc")
                .flag("-mmacosx-version-min=13.0")
                .flag("-Wall")
                .flag("-Wextra")
                .compile("qlen_sck_bridge");

            println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
            println!("cargo:rustc-link-lib=framework=CoreMedia");
            println!("cargo:rustc-link-lib=framework=CoreVideo");
            println!("cargo:rustc-link-lib=framework=CoreGraphics");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
    }
}
