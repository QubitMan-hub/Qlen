fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    #[cfg(target_os = "windows")]
    if target_os == "windows" {
        let icon_path = "../../assets/icons/qlen.ico";
        println!("cargo:rerun-if-changed={icon_path}");
        if std::path::Path::new(icon_path).exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon(icon_path);
            res.set("ProductName", "Qlen");
            res.set("FileDescription", "Qlen Zero-Copy Screen & Game Recorder");
            let _ = res.compile();
        }
    }

    #[cfg(target_os = "macos")]
    if target_os == "macos" {
        println!("cargo:rerun-if-changed=src/mac_ui_bridge.m");
        cc::Build::new()
            .file("src/mac_ui_bridge.m")
            .flag("-fobjc-arc")
            .flag("-mmacosx-version-min=13.0")
            .flag("-Wall")
            .flag("-Wextra")
            .compile("qlen_mac_ui_bridge");

        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }

    let _ = target_os;
}
