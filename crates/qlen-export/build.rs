fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(target_os = "macos")]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
            println!("cargo:rerun-if-changed=src/mac_clipboard.m");
            cc::Build::new()
                .file("src/mac_clipboard.m")
                .flag("-fobjc-arc")
                .flag("-mmacosx-version-min=13.0")
                .flag("-Wall")
                .flag("-Wextra")
                .compile("qlen_mac_clipboard");

            println!("cargo:rustc-link-lib=framework=AppKit");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
    }
}
